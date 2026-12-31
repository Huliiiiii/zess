use super::*;
use zess_plugin::{BufferPluginHandle, PageDataSource, PluginOutput, SymbolSourceFingerprint};
use zess_protocol::resource::{
    FilterKind, PageCacheEntry, PageCommandInput, PageDocument, PageId, PageInput, PageMetadata,
    PageSource, PageSplit, ResourceCacheInvalidation, ResourceEvent, ResourceRequest,
    ResourceUpdate, ResourceUpdateKind,
};

use super::files::FileWatch;
use zess_services::QueryTask;

mod cache;
mod documents;
mod file_save;
mod patches;
mod project_symbols;
mod results;
mod symbol_navigation;

pub(super) use file_save::{FileSave, SaveTarget};

const fn page_query(kind: FilterKind, text: String) -> Query {
    Query {
        kind: match kind {
            FilterKind::Plain => QueryKind::Plain,
            FilterKind::Glob => QueryKind::Glob,
            FilterKind::Regex => QueryKind::Regex,
        },
        text,
    }
}

#[derive(Clone, Copy)]
enum ComparisonRequest {
    Navigation,
    Symbol(SymbolSourceFingerprint),
    Project { request_id: u64 },
}

#[expect(
    clippy::large_enum_variant,
    reason = "The pending file read owns the index baseline and file watch until they can be passed directly to the document-opening path."
)]
enum WorktreeRead {
    Index,
    File {
        baseline: zess_git::IndexSnapshot,
        watch: FileWatch,
    },
}

#[expect(
    clippy::large_enum_variant,
    reason = "Pending source reads carry their worktree state inline between the index and file queries."
)]
enum PendingSourceTarget {
    Commit {
        line: usize,
        fullscreen: bool,
    },
    Worktree {
        path: PathBuf,
        target: zess_git::DiffTarget,
        request: ComparisonRequest,
        read: WorktreeRead,
    },
    StagedComparison {
        target: zess_git::DiffTarget,
        request: ComparisonRequest,
    },
}

struct PendingSource {
    task: QueryTask,
    generation: u64,
    target: PendingSourceTarget,
}

impl PendingSource {
    fn poll(
        &mut self,
        services: &mut NativeServices,
    ) -> Option<Result<zess_services::QueryResult>> {
        match services.poll_query(&mut self.task) {
            Ok(zess_services::QueryPoll::Pending) => None,
            Ok(zess_services::QueryPoll::Ready(result)) => Some(result),
            Err(error) => Some(Err(error)),
        }
    }

    const fn project_target(&self) -> Option<(zess_git::DiffSide, &zess_git::DiffTarget)> {
        match &self.target {
            PendingSourceTarget::StagedComparison {
                target,
                request: ComparisonRequest::Project { .. },
            } => Some((zess_git::DiffSide::Staged, target)),
            PendingSourceTarget::Worktree {
                target,
                request: ComparisonRequest::Project { .. },
                ..
            } => Some((zess_git::DiffSide::Unstaged, target)),
            _ => None,
        }
    }
}

enum SourceNavigation {
    Reading(PendingSource),
    ValidatingSymbol(symbol_navigation::SymbolValidation),
}

impl SourceNavigation {
    fn temporary_document(self) -> Option<u64> {
        match self {
            Self::Reading(_) => None,
            Self::ValidatingSymbol(validation) => validation.temporary_document(),
        }
    }
}

struct Subscription {
    page_id: PageId,
    model_id: PageId,
    source: PageSource,
    buffer: BufferId,
    view: ViewId,
    text_source: Option<BufferId>,
    text_version: Option<u64>,
    initialized_generation: Option<u64>,
    input: PageInput<ModeId>,
    options: serde_json::Map<String, Value>,
    watches: Vec<(QueryWatch, Observation)>,
    wake_at: Option<Instant>,
    git_worktree: Option<(zess_git::GitStatusRevision, zess_git::GitLineCountPhase)>,
    files_git: Option<FileGitPublication>,
    source_navigation: Option<SourceNavigation>,
    project_comparisons: Vec<PendingSource>,
    patches: patches::PublishedPatches,
}

#[derive(Default)]
struct FileGitPublication {
    previous: Option<Arc<zess_git::GitWorktreeSnapshot>>,
}

impl FileGitPublication {
    fn update(
        &mut self,
        services: &NativeServices,
        snapshot: &Arc<zess_git::GitWorktreeSnapshot>,
    ) -> Option<zess_git::GitWorktreeUpdate> {
        if self.previous.as_ref().is_some_and(|previous| {
            (previous.scan, previous.line_counts) == (snapshot.scan, snapshot.line_counts)
        }) {
            return None;
        }
        let update = self
            .previous
            .as_ref()
            .and_then(|previous| services.git_worktree_delta(snapshot, previous))
            .map_or_else(
                || zess_git::GitWorktreeUpdate::Snapshot((**snapshot).clone()),
                zess_git::GitWorktreeUpdate::Delta,
            );
        self.previous = Some(Arc::clone(snapshot));
        Some(update)
    }
}

impl Subscription {
    fn queue_source_read(&mut self, pending: PendingSource) {
        if pending.project_target().is_some() {
            self.project_comparisons.push(pending);
        } else {
            self.source_navigation = Some(SourceNavigation::Reading(pending));
        }
    }

    fn effective_options(&self, runtime: &ScriptRuntime) -> Value {
        runtime.view_options_with_overrides(self.source.kind.as_str(), Some(&self.options))
    }

    fn configure_view(&mut self, runtime: &ScriptRuntime, fields: Value) -> Result<Value> {
        Session::configure_view(
            runtime,
            Some(self.source.kind.as_str()),
            &mut self.options,
            fields,
        )
    }

    fn reconcile_output_selection(
        &mut self,
        input: &PluginInput,
        output: &mut PluginOutput,
        data_source: PageDataSource,
    ) {
        let waiting_for_rows = output.workspace_files.is_none()
            && output
                .display
                .as_ref()
                .is_some_and(|display| display.loading && display.rows.is_empty());
        if !waiting_for_rows || self.input.selection.primary.is_none() {
            if let Some(selection) = &output.selection {
                self.input.selection.clone_from(selection);
            }
            if let Some(display) = &output.display
                && output.workspace_files.is_none()
            {
                self.input.selection.reconcile(&display.rows);
                if self.input.selection != *input.view_selection() || output.selection.is_some() {
                    output.selection = Some(self.input.selection.clone());
                }
            }
        } else {
            output.selection = None;
        }
        if self.input.selection.primary != input.view_selection().primary
            && data_source != PageDataSource::WorktreeChanges
        {
            self.source_navigation
                .take_if(|pending| matches!(pending, SourceNavigation::Reading(_)));
        }
    }

    fn metadata(&self, runtime: &ScriptRuntime, options: Value) -> PageMetadata {
        PageMetadata {
            view_id: self.view,
            buffer_id: self.buffer,
            options,
            data_source: runtime.page_data_source(self.source.kind.as_str()),
        }
    }
}

struct ResourcePublication {
    update: ResourceUpdate,
    replaceable: bool,
}

impl ResourcePublication {
    const fn ordered(update: ResourceUpdate) -> Self {
        Self {
            update,
            replaceable: false,
        }
    }

    fn git_worktree(
        subscription_id: u64,
        generation: u64,
        update: zess_git::GitWorktreeUpdate,
    ) -> Self {
        Self::ordered(ResourceUpdate {
            subscription_id,
            generation,
            kind: ResourceUpdateKind::Page,
            document_scoped: false,
            cache: zess_protocol::resource::ResourceCacheUpdate::default(),
            metadata: None,
            document: None,
            output: PluginOutput {
                git_worktree: Some(update),
                ..PluginOutput::default()
            },
        })
    }
}

#[derive(Clone, Copy)]
enum ResourceDispatch {
    Ordered(u64),
    BackgroundProjection(u64),
    Inactive(PageId),
}

#[derive(Default)]
pub(super) struct Subscriptions {
    active: BTreeMap<u64, Subscription>,
    inactive: BTreeMap<PageId, Subscription>,
    project_symbols: BTreeMap<u64, zess_services::ProjectSymbolTask>,
    results: BTreeMap<u64, results::Results>,
    modified_buffers: HashSet<BufferId>,
    pub(super) fullscreen_documents: HashSet<BufferId>,
    pub(super) comparison_documents: HashSet<BufferId>,
    updates: Vec<ResourcePublication>,
    cache: cache::CachePublications,
    pub(super) workspace_changed: bool,
}

impl Subscriptions {
    pub(super) fn plugin_buffers(&self) -> impl Iterator<Item = (&str, bool)> {
        self.active
            .values()
            .chain(self.inactive.values())
            .map(|page| {
                (
                    page.source.kind.as_str(),
                    self.modified_buffers.contains(&page.buffer),
                )
            })
    }

    pub(super) fn validate_view_options(&self, runtime: &ScriptRuntime) -> Result<()> {
        for page in self.active.values().chain(self.inactive.values()) {
            runtime.validate_view_options_value(
                Some(page.source.kind.as_str()),
                &page.effective_options(runtime),
            )?;
        }
        Ok(())
    }

    pub(super) fn modified(&self) -> bool {
        !self.modified_buffers.is_empty()
    }

    fn publish_error(&mut self, subscription_id: u64, generation: u64, error: &anyhow::Error) {
        let page = self.active.get(&subscription_id);
        self.updates
            .push(ResourcePublication::ordered(ResourceUpdate {
                kind: if page.is_some() {
                    ResourceUpdateKind::Page
                } else {
                    ResourceUpdateKind::SubscriptionRejected
                },
                subscription_id,
                generation,
                document_scoped: page.is_some_and(|page| page.text_source.is_some()),
                metadata: None,
                document: None,
                cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                output: PluginOutput {
                    requests: vec![HostRequest::Error {
                        error: zess_error::ErrorReport::capture(error),
                    }],
                    ..PluginOutput::default()
                },
            }));
    }

    fn page_outcome(
        &self,
        subscription_id: u64,
        navigation: Vec<zess_plugin::Navigation>,
        document: Option<PageDocument>,
    ) -> zess_protocol::CommandOutcome {
        zess_protocol::CommandOutcome::PageApplied {
            page_id: self.active[&subscription_id].page_id,
            subscription_id,
            navigation,
            document,
        }
    }

    fn take_page_effects(
        &self,
        update: &mut ResourceUpdate,
    ) -> Option<zess_protocol::CommandOutcome> {
        use zess_plugin::Navigation;

        let navigation: Vec<_> = update
            .output
            .requests
            .extract_if(.., |request| {
                matches!(
                    request,
                    HostRequest::Navigate { .. }
                        | HostRequest::OpenBuffer { .. }
                        | HostRequest::Close
                )
            })
            .map(|request| match request {
                HostRequest::Navigate { navigation } => navigation,
                HostRequest::OpenBuffer {
                    kind,
                    argument,
                    focus,
                } => Navigation::Push {
                    kind,
                    argument,
                    focus,
                },
                HostRequest::Close => Navigation::Back,
                _ => unreachable!(),
            })
            .collect();
        let document = update.document.take();
        if navigation.is_empty() && document.is_none() {
            return None;
        }
        Some(self.page_outcome(update.subscription_id, navigation, document))
    }
}

impl Session {
    pub(super) fn page_buffer_kind(&self, id: u64) -> Option<&str> {
        self.client_state
            .resources
            .active
            .get(&id)
            .map(|page| page.source.kind.as_str())
    }

    pub(super) fn page_event_source(&self, id: u64) -> Option<(ViewId, BufferId)> {
        let page = self.client_state.resources.active.get(&id)?;
        Some((page.view, page.buffer))
    }

    pub(crate) fn has_page_subscription(&self, id: u64) -> bool {
        self.client_state.resources.active.contains_key(&id)
    }

    fn release_page(&mut self, id: u64) {
        if !self.has_page_subscription(id) {
            return;
        }
        let leaving = self.dispatch_page(id, "view_leaving", Value::Null);
        let mut page = self.client_state.resources.active.remove(&id).unwrap();
        let mut unpublished = Vec::new();
        self.client_state.resources.updates.retain(|publication| {
            let update = &publication.update;
            if update.subscription_id != id {
                return true;
            }
            if let Some(document) = &update.document
                && document.fullscreen
            {
                unpublished.push(document.buffer_id);
            }
            if let Some(buffer_id) = update.kind.temporary_comparison_document() {
                unpublished.push(buffer_id);
            }
            false
        });
        unpublished.extend(
            page.source_navigation
                .take()
                .and_then(SourceNavigation::temporary_document),
        );
        for buffer in unpublished {
            let _ = self.close_page_document(buffer, false);
        }
        page.project_comparisons.clear();
        page.wake_at = None;
        page.watches.clear();
        self.client_state.resources.cache.release_page(page.page_id);
        page.patches = patches::PublishedPatches::default();
        if let Err(error) = leaving {
            self.client_state.status = zess_protocol::SessionStatus::from_error(
                &error.context(format!("leaving {}", page.source.kind)),
            );
        }
        self.client_state
            .resources
            .inactive
            .insert(page.page_id, page);
    }

    fn discard_page(&mut self, page_id: PageId) {
        self.client_state.resources.cache.invalidate_page(page_id);
        if let Some((&id, _)) = self
            .client_state
            .resources
            .active
            .iter()
            .find(|(_, page)| page.page_id == page_id)
        {
            self.release_page(id);
        }
        let Some(page) = self.client_state.resources.inactive.remove(&page_id) else {
            return;
        };
        let shared = self
            .client_state
            .resources
            .active
            .values()
            .chain(self.client_state.resources.inactive.values())
            .any(|other| other.buffer == page.buffer);
        if !shared {
            self.client_state.resources.workspace_changed |= self
                .client_state
                .resources
                .modified_buffers
                .remove(&page.buffer);
        }
        if let Some(runtime) = &mut self.scripts {
            if shared {
                runtime.remove_buffer_view(page.buffer, page.view);
            } else {
                runtime.remove_buffer(page.buffer);
            }
        }
    }

    pub(super) fn discard_page_model(&mut self, model: PageId) {
        let resources = &self.client_state.resources;
        let pages = resources
            .active
            .values()
            .chain(resources.inactive.values())
            .filter(|page| page.model_id == model)
            .map(|page| page.page_id)
            .collect::<Vec<_>>();
        for page_id in pages {
            self.discard_page(page_id);
        }
    }

    pub(crate) fn refresh_modified_page_models(
        &self,
        workspace: &mut zess_protocol::workspace_view::WorkspaceView,
    ) {
        let resources = &self.client_state.resources;
        let modified: HashSet<_> = resources
            .active
            .values()
            .chain(resources.inactive.values())
            .filter(|page| resources.modified_buffers.contains(&page.buffer))
            .map(|page| page.model_id)
            .collect();
        workspace.modified_models = workspace
            .stack_pages()
            .chain(
                workspace
                    .pages
                    .iter()
                    .flat_map(zess_protocol::workspace_view::PanePages::positions),
            )
            .map(zess_protocol::workspace_view::PagePosition::model_id)
            .filter(|id| modified.contains(id))
            .collect();
    }

    pub(crate) fn detach_resources(
        &mut self,
        workspace: Option<&zess_protocol::workspace_view::WorkspaceView>,
        retained_document: impl Fn(BufferId) -> bool,
    ) {
        self.client_state
            .open_drafts
            .retain(|&id| retained_document(id));
        self.client_state.stack_documents.clear();
        if let Some(workspace) = workspace {
            self.client_state.stack_documents.extend(
                workspace
                    .stack_documents()
                    .filter(|id| self.result_documents.contains_key(id)),
            );
        }
        self.client_state.resources.project_symbols.clear();
        self.client_state.resources.results.clear();
        self.release_unused_result_documents();
        let ids = self
            .client_state
            .resources
            .active
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for id in ids {
            self.release_page(id);
        }
        let comparisons = std::mem::take(&mut self.client_state.resources.comparison_documents);
        if !comparisons.is_empty() {
            for id in comparisons {
                self.buffers.remove(&id);
            }
            self.client_state.resources.workspace_changed = true;
        }
        self.client_state.resources.cache = cache::CachePublications::default();
        if let Some(workspace) = workspace {
            let retained: HashSet<_> = workspace
                .pages
                .iter()
                .flat_map(zess_protocol::workspace_view::PanePages::positions)
                .map(|page| page.page_id)
                .collect();
            // A covered clone may have never subscribed. Its source can still own the only model.
            let stack_models: HashSet<_> = workspace
                .stack_pages()
                .map(zess_protocol::workspace_view::PagePosition::model_id)
                .collect();
            let watermarks: BTreeMap<_, _> = workspace
                .page_watermarks
                .iter()
                .map(|id| (id.context_epoch, id.sequence))
                .collect();
            let retired = self
                .client_state
                .resources
                .inactive
                .values()
                .filter(|page| {
                    let id = page.page_id;
                    watermarks
                        .get(&id.context_epoch)
                        .is_some_and(|&last| id.sequence <= last)
                        && !retained.contains(&id)
                        && !stack_models.contains(&page.model_id)
                })
                .map(|page| page.page_id)
                .collect::<Vec<_>>();
            for page_id in retired {
                self.discard_page(page_id);
            }
        }
        let unclaimed = self
            .client_state
            .resources
            .fullscreen_documents
            .iter()
            .copied()
            .filter(|id| !retained_document(*id))
            .filter(|id| {
                !self
                    .client_state
                    .operation_completions
                    .iter()
                    .any(|(_, outcome)| {
                        matches!(outcome, zess_protocol::CommandOutcome::PageApplied {
                    document: Some(document), ..
                } if document.fullscreen && document.buffer_id == *id)
                    })
            })
            .collect::<Vec<_>>();
        for id in unclaimed {
            if self.client_state.commit_message_buffer() == Some(id) {
                self.cancel_commit_editor();
            } else {
                let _ = self.close_page_document(id, false);
            }
        }
    }

    fn initialize_resource_page(
        &mut self,
        id: u64,
        event: &str,
        argument: Value,
        restore_filter: bool,
        selection: Option<ItemSelection>,
    ) -> Result<()> {
        if event == "init" {
            self.client_state
                .resources
                .active
                .get_mut(&id)
                .unwrap()
                .initialized_generation = None;
        }
        let start = self.client_state.resources.updates.len();
        self.dispatch_page(id, event, argument)?;
        if restore_filter {
            self.dispatch_page(id, "filter_changed", Value::Null)?;
        }
        let page = self.client_state.resources.active.get_mut(&id).unwrap();
        if let Some(mut selection) = selection
            && let Some(primary) = &selection.primary
            && page.input.selection != selection
        {
            let display = self.client_state.resources.updates[start..]
                .iter()
                .rev()
                .map(|publication| &publication.update)
                .filter(|update| update.subscription_id == id)
                .find_map(|update| update.output.display.as_ref());
            if display.is_none_or(|display| {
                (display.loading && display.rows.is_empty())
                    || display.rows.iter().any(|row| &row.id == primary)
            }) {
                if let Some(display) = display.filter(|display| !display.rows.is_empty()) {
                    selection.reconcile(&display.rows);
                }
                page.input.selection = selection;
                let start = self.client_state.resources.updates.len();
                self.dispatch_page(
                    id,
                    "select",
                    json!(SelectionChange {
                        navigation: Some(zess_plugin::ItemNavigation::Jump)
                    }),
                )?;
                if let Some(update) = self.client_state.resources.updates[start..]
                    .iter_mut()
                    .map(|publication| &mut publication.update)
                    .find(|update| update.subscription_id == id)
                {
                    update.output.selection.get_or_insert_with(|| {
                        self.client_state.resources.active[&id]
                            .input
                            .selection
                            .clone()
                    });
                }
            }
        }
        self.client_state
            .resources
            .active
            .get_mut(&id)
            .unwrap()
            .initialized_generation = Some(self.generation);
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Opening a resource preserves the model identity across restoration and cloning, then registers the active subscription with the corresponding selection."
    )]
    fn open_resource(
        &mut self,
        id: u64,
        page_id: PageId,
        clone_from: Option<PageSplit>,
        source: PageSource,
        input: PageInput,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.has_page_subscription(id)
                && !self
                    .client_state
                    .resources
                    .active
                    .values()
                    .any(|page| page.page_id == page_id),
            "page subscription already exists"
        );
        let input = input.map_mode(|name| self.identities.intern_mode(&name));
        let model_id = clone_from.map_or(page_id, |origin| origin.model);
        let text_source = self.plugin_text_source(source.kind.as_str(), input.source_buffer)?;
        if let Some(page) = self.client_state.resources.inactive.get(&page_id) {
            anyhow::ensure!(
                page.model_id == model_id
                    && page.source == source
                    && page.text_source == text_source,
                "retained page belongs to a different source"
            );
        }
        let mut argument = source.argument.clone();
        let native = self
            .scripts
            .as_ref()
            .is_some_and(|runtime| runtime.is_native_buffer(source.kind.as_str()));
        let (page, event, restore_filter) =
            if let Some(mut page) = self.client_state.resources.inactive.remove(&page_id) {
                let reinitialize = !native && page.initialized_generation != Some(self.generation);
                let restore_filter =
                    page.input.filter != input.filter || (reinitialize && input.filter.is_some());
                page.input = input;
                let event = if reinitialize { "init" } else { "view_entered" };
                (page, event, restore_filter)
            } else {
                let mut existing = self
                    .client_state
                    .resources
                    .active
                    .values()
                    .chain(self.client_state.resources.inactive.values());
                let parent = clone_from
                    .and_then(|origin| existing.clone().find(|page| page.page_id == origin.source));
                let model = parent.or_else(|| existing.find(|page| page.model_id == model_id));
                let (buffer, event, options, restore_filter) = if let Some(model) = model {
                    anyhow::ensure!(
                        model.model_id == model_id
                            && model.source == source
                            && model.text_source == text_source,
                        "split source does not match the new page"
                    );
                    if !native && model.initialized_generation != Some(self.generation) {
                        (
                            model.buffer,
                            "init",
                            parent.map_or_else(Default::default, |parent| parent.options.clone()),
                            input.filter.is_some(),
                        )
                    } else if parent.is_some() {
                        argument = json!({"source_view": model.view});
                        (
                            model.buffer,
                            "view_cloned",
                            model.options.clone(),
                            model.input.filter != input.filter,
                        )
                    } else {
                        (
                            model.buffer,
                            "view_entered",
                            serde_json::Map::default(),
                            input.filter.is_some(),
                        )
                    }
                } else {
                    (
                        self.id(),
                        "init",
                        serde_json::Map::default(),
                        input.filter.is_some(),
                    )
                };
                (
                    Subscription {
                        page_id,
                        model_id,
                        source,
                        buffer,
                        view: self.id(),
                        text_source,
                        text_version: None,
                        initialized_generation: None,
                        input,
                        options,
                        watches: Vec::new(),
                        wake_at: None,
                        git_worktree: None,
                        files_git: None,
                        source_navigation: None,
                        project_comparisons: Vec::new(),
                        patches: patches::PublishedPatches::default(),
                    },
                    event,
                    restore_filter,
                )
            };
        let selection = (restore_filter || event == "init").then(|| page.input.selection.clone());
        self.client_state.resources.active.insert(id, page);
        self.initialize_resource_page(id, event, argument, restore_filter, selection)
    }

    fn page_output(
        &mut self,
        id: u64,
        mut input: PluginInput,
        mut output: PluginOutput,
    ) -> Result<ResourceUpdate> {
        let page = self.client_state.resources.active.get_mut(&id).unwrap();
        let generation = page.input.generation;
        if let Some(snapshot) = &output.git_worktree {
            page.git_worktree = Some(snapshot.position());
        }
        let document_scoped = page.text_source.is_some();
        if let Some(watches) = output.watches.take() {
            Self::observe_queries(&mut self.services.borrow_mut(), &mut page.watches, watches)?;
        }
        let runtime = self.scripts.as_mut().unwrap();
        let mut requests = Vec::new();
        for request in std::mem::take(&mut output.requests) {
            match request {
                HostRequest::Schedule { after_ms } => {
                    page.wake_at =
                        Some(Instant::now() + Duration::from_millis(after_ms.clamp(10, 60_000)));
                }
                HostRequest::ConfigureView { options } => {
                    input.options = page.configure_view(runtime, options)?;
                }
                _ => requests.push(request),
            }
        }
        let metadata = page.metadata(runtime, std::mem::take(&mut input.options));
        page.reconcile_output_selection(&input, &mut output, metadata.data_source);
        if metadata.data_source == PageDataSource::WorkspaceFiles {
            page.files_git.get_or_insert_default();
        } else {
            page.files_git = None;
        }
        let mut document = None;
        for request in requests {
            if self.blocks_script_confirmation(&request) {
                continue;
            }
            match self.page_document_request(request)? {
                documents::PageEffect::Handled => {}
                documents::PageEffect::Request(request) => output.requests.push(request),
                documents::PageEffect::Document(opened) => {
                    document = Some(opened);
                    break;
                }
            }
        }
        let page = &self.client_state.resources.active[&id];
        if let Some(patch) = self
            .client_state
            .git_patch
            .as_ref()
            .filter(|patch| patch.targets_page(page.buffer))
            && let Some(display) = &mut output.display
        {
            display.loading = true;
            patch.publish_command(&mut display.status);
        }
        Ok(ResourceUpdate {
            kind: ResourceUpdateKind::Page,
            subscription_id: id,
            generation,
            document_scoped,
            output,
            cache: zess_protocol::resource::ResourceCacheUpdate::default(),
            metadata: Some(metadata),
            document,
        })
    }

    fn dispatch_page(&mut self, id: u64, event: &str, argument: Value) -> Result<()> {
        self.dispatch_page_event(ResourceDispatch::Ordered(id), event, argument, None, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The dispatch ties plugin output to its initiating page and command, retaining operation completions even if applying the page output fails."
    )]
    fn dispatch_page_event(
        &mut self,
        dispatch: ResourceDispatch,
        event: &str,
        argument: impl Into<PluginArgument>,
        command: Option<&PageCommandInput>,
        prompt_query: Option<Query>,
    ) -> Result<()> {
        let runtime = self
            .scripts
            .as_ref()
            .context("plugin runtime unavailable")?;
        let resources = &self.client_state.resources;
        let page = match dispatch {
            ResourceDispatch::Ordered(id) | ResourceDispatch::BackgroundProjection(id) => {
                resources.active.get(&id)
            }
            ResourceDispatch::Inactive(page_id) => resources.inactive.get(&page_id),
        }
        .context("page subscription is closed")?;
        let kind = page.source.kind.clone();
        let kind = kind.as_str();
        let background_projection = matches!(dispatch, ResourceDispatch::BackgroundProjection(_))
            && page.text_source.is_none()
            && runtime.rebuilds_page_projection(kind);
        let fields = runtime.context_fields(kind, event);
        let refresh_fields = runtime.context_fields(kind, "refresh");
        let refresh_context_current = refresh_fields
            .iter()
            .filter(|field| field.starts_with("text."))
            .all(|field| fields.contains(field));
        if event == "render"
            && fields.iter().any(|field| field == "text.symbols")
            && refresh_fields.iter().any(|field| field == "text.symbols")
            && let Some(text) = page
                .text_source
                .and_then(|buffer| self.buffers.get_mut(&buffer))
                .and_then(Buffer::text)
            && !text.poll_outline_syntax()
        {
            return Ok(());
        }
        let options = page.effective_options(runtime);
        let (argument, query_changes, resource_argument) = argument.into().into_input();
        let mut input = PluginInput {
            buffer_id: page.buffer,
            view_id: page.view,
            generation: self.generation,
            preview_debounce: runtime.editor_options().preview_debounce,
            preview_area: Some(Rect {
                x: 0,
                y: 0,
                width: page.input.preview_width,
                height: page.input.preview_height,
            }),
            event: event.into(),
            argument,
            query_changes,
            resource_argument,
            query: prompt_query
                .or_else(|| {
                    page.input
                        .filter
                        .as_ref()
                        .map(|filter| page_query(filter.kind, filter.text.clone()))
                })
                .or_else(|| (event == "filter_changed").then(Query::default)),
            options,
            mode: page.input.mode,
            selection: command
                .map_or(&page.input.selection, |command| &command.selection)
                .clone(),
            item_selection_source: command.map_or(ItemSelectionSource::View, |command| {
                ItemSelectionSource::PageCommand(command.item_source_revision)
            }),
            view_selection: command
                .filter(|command| command.selection != page.input.selection)
                .map(|_| page.input.selection.clone()),
            register: command.map_or(page.input.register, |command| command.register),
            context: PluginContext::default(),
        };
        input.context = self.plugin_context(page.text_source, &fields);
        let mut output = self.dispatch_plugin(kind, &input)?;
        let changed_buffer = (output.changed && event != "render").then_some(input.buffer_id);
        let command_error = output.command_error.take();
        let replaceable = background_projection
            && self.client_state.pending_operations.is_empty()
            && self.client_state.git_patch.is_none()
            && output.pending_operations.is_empty()
            && output.completed_operations.is_empty()
            && output.git_worktree.is_none()
            && command_error.is_none()
            && output.modified.is_none_or(|modified| {
                modified
                    == self
                        .client_state
                        .resources
                        .modified_buffers
                        .contains(&input.buffer_id)
            })
            && output.requests.iter().all(|request| {
                matches!(
                    request,
                    HostRequest::Preview { focus: false, .. }
                        | HostRequest::PreviewGroup { focus: false, .. }
                        | HostRequest::PreviewPending
                        | HostRequest::Schedule { .. }
                        | HostRequest::ConfigurePreview { .. }
                )
            });
        if let Some(modified) = output.modified {
            self.client_state.resources.workspace_changed |= if modified {
                self.client_state
                    .resources
                    .modified_buffers
                    .insert(input.buffer_id)
            } else {
                self.client_state
                    .resources
                    .modified_buffers
                    .remove(&input.buffer_id)
            };
        } else {
            output.modified = Some(
                self.client_state
                    .resources
                    .modified_buffers
                    .contains(&input.buffer_id),
            );
        }
        self.client_state
            .pending_operations
            .extend(std::mem::take(&mut output.pending_operations));
        let mut completed = std::mem::take(&mut output.completed_operations);
        let (ResourceDispatch::Ordered(id) | ResourceDispatch::BackgroundProjection(id)) = dispatch
        else {
            self.complete_operations(completed);
            if let Some(error) = command_error {
                return Err(error.into());
            }
            return Ok(());
        };
        if refresh_context_current {
            self.client_state
                .resources
                .active
                .get_mut(&id)
                .unwrap()
                .text_version = input.context.text.as_ref().map(|text| text.version);
        }
        let opened = completed.iter().position(|completion| {
            matches!(
                completion.result,
                zess_plugin::OperationResult::DocumentOpened
            )
        });
        let mut update = match self.page_output(id, input, output) {
            Ok(update) => update,
            Err(error) => {
                self.fail_completed_operations(completed, &error);
                return Err(error);
            }
        };
        if let Some(index) = opened {
            let completion = completed.remove(index);
            let outcome = match update.document.take() {
                Some(document) => {
                    self.client_state
                        .resources
                        .page_outcome(id, Vec::new(), Some(document))
                }
                None => zess_protocol::CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message("missing opened page document"),
                },
            };
            self.finish_operation(completion.operation_id, outcome);
        }
        self.complete_operations(completed);
        if command.is_some()
            && let Some(operation_id) = self.client_state.current_operation.clone()
            && let Some(outcome) = self.client_state.resources.take_page_effects(&mut update)
        {
            self.finish_operation(operation_id, outcome);
        }
        self.client_state
            .resources
            .updates
            .push(ResourcePublication {
                update,
                replaceable,
            });
        if let Some(buffer) = changed_buffer {
            let siblings = self
                .client_state
                .resources
                .active
                .iter()
                .filter_map(|(&other, page)| {
                    (other != id && page.buffer == buffer).then_some(other)
                })
                .collect::<Vec<_>>();
            for other in siblings {
                self.dispatch_page(other, "render", Value::Null)?;
            }
        }
        if let Some(error) = command_error {
            return Err(error.into());
        }
        Ok(())
    }

    fn page_save_target(&self, model: PageId) -> Result<(ResourceDispatch, BufferId)> {
        let resources = &self.client_state.resources;
        let (dispatch, buffer) = if let Some((&id, page)) = resources
            .active
            .iter()
            .find(|(_, page)| page.model_id == model)
        {
            (ResourceDispatch::Ordered(id), page.buffer)
        } else {
            let page = resources
                .inactive
                .values()
                .find(|page| page.model_id == model)
                .context("page model is closed")?;
            (ResourceDispatch::Inactive(page.page_id), page.buffer)
        };
        Ok((dispatch, buffer))
    }

    pub(super) fn save_page(&mut self, model: PageId) -> Result<()> {
        let (dispatch, buffer) = self.page_save_target(model)?;
        if self.defer_file_save(buffer, SaveTarget::Model(model))? {
            return Ok(());
        }
        self.write_model(dispatch, buffer)
    }

    fn write_model(&mut self, dispatch: ResourceDispatch, buffer: BufferId) -> Result<()> {
        self.dispatch_page_event(dispatch, "save", Value::Null, None, None)?;
        anyhow::ensure!(
            !self
                .client_state
                .resources
                .modified_buffers
                .contains(&buffer),
            "page still has unsaved changes"
        );
        Ok(())
    }

    fn write_page(&mut self, subscription_id: u64) -> Result<bool> {
        self.dispatch_page(subscription_id, "save", Value::Null)?;
        let resources = &self.client_state.resources;
        Ok(!resources
            .modified_buffers
            .contains(&resources.active[&subscription_id].buffer))
    }

    pub(super) fn submit_page_prompt(
        &mut self,
        subscription_id: u64,
        input: &PageCommandInput,
        purpose: &str,
        confirmation: Option<&str>,
        text: &str,
        cancelled: bool,
    ) -> Result<()> {
        self.dispatch_page_event(
            ResourceDispatch::Ordered(subscription_id),
            "layer_result",
            layer_result(purpose, text, cancelled, confirmation),
            Some(input),
            None,
        )
    }

    pub(crate) fn page_request(
        &mut self,
        subscription_id: u64,
        input: &PageCommandInput,
        request: HostRequest,
    ) -> Result<()> {
        let page = self
            .client_state
            .resources
            .active
            .get(&subscription_id)
            .context("page subscription is closed")?;
        match request {
            HostRequest::BufferEvent {
                kind,
                event,
                argument,
            } => {
                anyhow::ensure!(
                    page.source.kind.as_str() == kind,
                    "command requires a {kind} buffer"
                );
                if event == "save"
                    && self.defer_file_save(
                        page.buffer,
                        SaveTarget::Page {
                            subscription_id,
                            page_id: page.page_id,
                            close: false,
                        },
                    )?
                {
                    return Ok(());
                }
                self.dispatch_page_buffer_event(subscription_id, input, &kind, &event, argument)
            }
            HostRequest::Action { name, .. } if matches!(name.as_str(), "write" | "write-quit") => {
                if self.defer_file_save(
                    page.buffer,
                    SaveTarget::Page {
                        subscription_id,
                        page_id: page.page_id,
                        close: name == "write-quit",
                    },
                )? {
                    return Ok(());
                }
                if self.write_page(subscription_id)? && name == "write-quit" {
                    self.page_request(subscription_id, input, HostRequest::Close)?;
                }
                Ok(())
            }
            HostRequest::Yank { values, register } => self.yank(values, register.unwrap_or('"')),
            request => {
                let generation = page.input.generation;
                let document_scoped = page.text_source.is_some();
                let (requests, document, metadata) =
                    if let HostRequest::ConfigureView { options } = request {
                        let runtime = self
                            .scripts
                            .as_ref()
                            .context("plugin runtime unavailable")?;
                        let page = self
                            .client_state
                            .resources
                            .active
                            .get_mut(&subscription_id)
                            .unwrap();
                        let effective = page.configure_view(runtime, options)?;
                        let metadata = page.metadata(runtime, effective);
                        (Vec::new(), None, Some(metadata))
                    } else {
                        match self.page_document_request(request)? {
                            documents::PageEffect::Handled => (Vec::new(), None, None),
                            documents::PageEffect::Request(request) => (vec![request], None, None),
                            documents::PageEffect::Document(document) => {
                                (Vec::new(), Some(document), None)
                            }
                        }
                    };
                let mut update = ResourceUpdate {
                    kind: ResourceUpdateKind::Page,
                    subscription_id,
                    generation,
                    document_scoped,
                    metadata,
                    document,
                    cache: zess_protocol::resource::ResourceCacheUpdate::default(),
                    output: PluginOutput {
                        requests,
                        ..PluginOutput::default()
                    },
                };
                if self.client_state.current_operation.is_some()
                    && let Some(outcome) =
                        self.client_state.resources.take_page_effects(&mut update)
                {
                    self.client_state.operation_outcome = Some(outcome);
                }
                self.client_state
                    .resources
                    .updates
                    .push(ResourcePublication::ordered(update));
                Ok(())
            }
        }
    }

    fn dispatch_page_buffer_event(
        &mut self,
        subscription_id: u64,
        input: &PageCommandInput,
        kind: &str,
        event: &str,
        argument: Value,
    ) -> Result<()> {
        if matches!(event, "left" | "right" | "toggle")
            && self
                .scripts
                .as_ref()
                .is_some_and(|runtime| runtime.page_data_source(kind).uses_file_tree())
        {
            let page = self
                .client_state
                .resources
                .active
                .get_mut(&subscription_id)
                .unwrap();
            page.input.generation = page.input.generation.max(input.generation);
        }
        let result = self.dispatch_page_event(
            ResourceDispatch::Ordered(subscription_id),
            event,
            argument,
            Some(input),
            None,
        );
        let current = &mut self
            .client_state
            .resources
            .active
            .get_mut(&subscription_id)
            .unwrap()
            .input;
        if current.generation == input.generation {
            current.register = None;
        }
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The event router applies generation and navigation supersession before opening a source or dispatching the event to its registered page."
    )]
    fn update_resource(&mut self, subscription_id: u64, input: PageInput, event: ResourceEvent) {
        let Some(page) = self.client_state.resources.active.get_mut(&subscription_id) else {
            return;
        };
        if input.generation < page.input.generation {
            return;
        }
        let generation = input.generation;
        let comparison = match &event {
            ResourceEvent::OpenGitSymbol { source, .. } => ComparisonRequest::Symbol(*source),
            _ => ComparisonRequest::Navigation,
        };
        let discarded_symbol = if event.supersedes_source_navigation()
            && (matches!(
                event,
                ResourceEvent::OpenGitComparison { .. } | ResourceEvent::OpenGitSymbol { .. }
            ) || self.scripts.as_ref().is_none_or(|runtime| {
                runtime.page_data_source(page.source.kind.as_str())
                    != PageDataSource::WorktreeChanges
            })) {
            page.source_navigation
                .take()
                .and_then(SourceNavigation::temporary_document)
        } else {
            None
        };
        if matches!(event, ResourceEvent::Register) {
            page.input.generation = generation;
            page.input.register = input.register;
        } else {
            page.input = input.map_mode(|name| self.identities.intern_mode(&name));
        }
        if let Some(buffer_id) = discarded_symbol {
            let _ = self.close_page_document(buffer_id, false);
        }
        let (name, argument, prompt_query) = match event {
            ResourceEvent::Register => return,
            ResourceEvent::OpenSource {
                path,
                line,
                fullscreen,
            } => {
                let result = self.open_page_worktree_source(
                    &path,
                    line,
                    if fullscreen {
                        SnapshotPresentation::Fullscreen
                    } else {
                        SnapshotPresentation::Editor
                    },
                );
                self.publish_source_navigation(subscription_id, generation, result);
                return;
            }
            ResourceEvent::CommitSource {
                commit,
                path,
                line,
                fullscreen,
            } => {
                let result = self
                    .services
                    .borrow_mut()
                    .start_query(zess_services::QueryRequest::Blob { commit, path })
                    .map(|task| PendingSource {
                        task,
                        generation,
                        target: PendingSourceTarget::Commit { line, fullscreen },
                    });
                self.queue_page_source_read(subscription_id, generation, result);
                return;
            }
            ResourceEvent::OpenGitComparison { side, target }
            | ResourceEvent::OpenGitSymbol { side, target, .. } => {
                self.queue_page_comparison(subscription_id, generation, side, target, comparison);
                return;
            }

            ResourceEvent::Select { navigation } => (
                "select",
                json!(SelectionChange {
                    navigation: Some(navigation)
                })
                .into(),
                None,
            ),
            ResourceEvent::FileDirectories { paths } => (
                "file_directories",
                PluginArgument::Resource(zess_plugin::ResourceArgument::FileDirectories(paths)),
                None,
            ),
            ResourceEvent::MiniBufferChanged {
                purpose,
                text,
                query_kind,
            } => (
                "minibuffer_changed",
                json!({"purpose": purpose, "text": text}).into(),
                Some(page_query(query_kind, text)),
            ),
            ResourceEvent::FilterChanged => ("filter_changed", Value::Null.into(), None),
            ResourceEvent::SearchNextPage { start } => (
                "next-page",
                PluginArgument::Resource(zess_plugin::ResourceArgument::SearchNextPage(start)),
                None,
            ),
            ResourceEvent::ModeChanged => ("mode_changed", Value::Null.into(), None),
            ResourceEvent::Resize => ("render", Value::Null.into(), None),
            ResourceEvent::Refresh => ("refresh", Value::Null.into(), None),
        };
        if let Err(error) = self.dispatch_page_event(
            ResourceDispatch::Ordered(subscription_id),
            name,
            argument,
            None,
            prompt_query,
        ) {
            self.client_state
                .resources
                .publish_error(subscription_id, generation, &error);
        }
    }

    fn queue_page_source_read(
        &mut self,
        subscription_id: u64,
        generation: u64,
        result: Result<PendingSource>,
    ) {
        match result {
            Ok(pending) => {
                self.client_state
                    .resources
                    .active
                    .get_mut(&subscription_id)
                    .unwrap()
                    .source_navigation = Some(SourceNavigation::Reading(pending));
            }
            Err(error) => self.publish_source_navigation(subscription_id, generation, Err(error)),
        }
    }

    fn queue_page_comparison(
        &mut self,
        subscription_id: u64,
        generation: u64,
        side: zess_git::DiffSide,
        target: zess_git::DiffTarget,
        request: ComparisonRequest,
    ) {
        let result = self.start_git_comparison(side, target, generation, request);
        match result {
            Ok(pending) => {
                let page = self
                    .client_state
                    .resources
                    .active
                    .get_mut(&subscription_id)
                    .unwrap();
                page.queue_source_read(pending);
            }
            Err(error) => {
                self.publish_git_comparison(subscription_id, generation, request, Err(error));
            }
        }
    }

    pub(crate) fn handle_resource(&mut self, request: ResourceRequest) {
        let (id, generation, result) = match request {
            ResourceRequest::ResolveResults {
                request_id,
                locations,
            } => {
                self.resolve_results(request_id, locations);
                return;
            }
            ResourceRequest::ReleaseResults { request_id } => {
                self.release_results(request_id);
                return;
            }
            ResourceRequest::GitWorktree { subscription_id } => {
                if let Some(page) = self.client_state.resources.active.get(&subscription_id)
                    && let Some(snapshot) = self.services.borrow().git_worktree()
                {
                    self.client_state
                        .resources
                        .updates
                        .push(ResourcePublication::git_worktree(
                            subscription_id,
                            page.input.generation,
                            zess_git::GitWorktreeUpdate::Snapshot((**snapshot).clone()),
                        ));
                }
                return;
            }
            ResourceRequest::ProjectSymbols {
                subscription_id,
                targets,
            } => (
                subscription_id,
                0,
                self.start_project_symbols(subscription_id, targets),
            ),
            ResourceRequest::ProjectComparison {
                subscription_id,
                request_id,
                side,
                target,
            } => {
                let Some(page) = self.client_state.resources.active.get_mut(&subscription_id)
                else {
                    return;
                };
                let generation = page.input.generation;
                page.project_comparisons
                    .retain(|pending| pending.project_target() != Some((side, &target)));
                self.queue_page_comparison(
                    subscription_id,
                    generation,
                    side,
                    target,
                    ComparisonRequest::Project { request_id },
                );
                return;
            }
            ResourceRequest::StackDocuments { buffers } => {
                self.client_state.stack_documents = buffers.into_iter().collect();
                self.release_unused_result_documents();
                return;
            }
            ResourceRequest::CacheInterest { entries } => {
                self.client_state.resources.cache.set_interest(entries);
                return;
            }
            ResourceRequest::Subscribe {
                subscription_id,
                page_id,
                clone_from,
                source,
                input,
            } => (
                subscription_id,
                input.generation,
                self.open_resource(subscription_id, page_id, clone_from, source, input),
            ),
            ResourceRequest::Update {
                subscription_id,
                event,
                input,
            } => {
                self.update_resource(subscription_id, input, event);
                return;
            }
            ResourceRequest::Discard { page_id } => {
                self.discard_page(page_id);
                return;
            }
            ResourceRequest::DiscardModel { model } => {
                self.discard_page_model(model);
                return;
            }
            ResourceRequest::Release { subscription_id } => {
                self.client_state
                    .resources
                    .project_symbols
                    .remove(&subscription_id);
                self.release_page(subscription_id);
                return;
            }
        };
        if let Err(error) = result {
            self.client_state
                .resources
                .publish_error(id, generation, &error);
        }
    }

    pub(super) fn reload_resource_pages(&mut self) -> Result<()> {
        self.client_state.resources.cache.invalidate_all();
        let ids = self
            .client_state
            .resources
            .active
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut failure = None;
        for id in ids {
            let page = self.client_state.resources.active.get_mut(&id).unwrap();
            let generation = page.input.generation;
            let result = if self
                .scripts
                .as_ref()
                .unwrap()
                .is_native_buffer(page.source.kind.as_str())
            {
                self.dispatch_page(id, "render", Value::Null)
            } else {
                page.watches.clear();
                page.wake_at = None;
                let argument = page.source.argument.clone();
                let restore_filter = page.input.filter.is_some();
                let selection = page.input.selection.clone();
                self.initialize_resource_page(id, "init", argument, restore_filter, Some(selection))
            };
            if let Err(error) = result {
                let kind = &self.client_state.resources.active[&id].source.kind;
                let error = error.context(format!(
                    "could not refresh {kind} page after installing the configuration"
                ));
                self.client_state
                    .resources
                    .publish_error(id, generation, &error);
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn tick_resources(&mut self, filesystem_changed: bool, review_changed: bool) {
        self.poll_results();
        self.poll_project_symbols();
        self.poll_symbol_validations();
        self.client_state.resources.cache.poll();
        self.poll_page_sources();
        let now = Instant::now();
        let services = self.services.borrow();
        let inventory = services.git_worktree();
        let git_worktree = inventory.map(|snapshot| (snapshot.scan, snapshot.line_counts));
        let mut events = Vec::new();
        let mut file_badge_updates = Vec::new();
        let review = review_changed.then(|| -> BufferPluginHandle { self.builtins.review.clone() });
        let previous = self.client_state.plugin_revision;
        let changed = self
            .scripts
            .as_ref()
            .filter(|runtime| runtime.state_revision() != previous);
        for (&id, page) in &mut self.client_state.resources.active {
            let kind = page.source.kind.as_str();
            let mut refresh = changed
                .is_some_and(|runtime| runtime.page_changed_since(kind, previous))
                || review.as_ref().is_some_and(|review| {
                    self.scripts
                        .as_ref()
                        .is_some_and(|runtime| runtime.uses_native_buffer(kind, review))
                });
            if let Some(publication) = &mut page.files_git
                && let Some(snapshot) = inventory
                && page
                    .watches
                    .iter()
                    .any(|(query, _)| *query == QueryWatch::GitStatus)
                && let Some(update) = publication.update(&services, snapshot)
            {
                file_badge_updates.push(ResourcePublication::git_worktree(
                    id,
                    page.input.generation,
                    update,
                ));
            }
            let queries = page
                .watches
                .iter_mut()
                .filter_map(|(query, observation)| {
                    if observation.changed() {
                        observation.acknowledge();
                        Some(query.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            let refresh_fs = filesystem_changed
                && self.scripts.as_ref().is_some_and(|runtime| {
                    runtime
                        .context_fields(page.source.kind.as_str(), "fs_changed")
                        .iter()
                        .any(|field| field == "fs.revision")
                });
            if refresh_fs || !queries.is_empty() {
                let changes = if refresh_fs {
                    QueryChanges::All
                } else {
                    QueryChanges::Watched(queries)
                };
                events.push((id, "fs_changed", PluginArgument::QueryChanges(changes)));
            }
            let mut text = page
                .text_source
                .and_then(|buffer| self.buffers.get_mut(&buffer))
                .and_then(Buffer::text);
            let version = text.as_ref().map(|text| text.version());
            if version != page.text_version
                && let Some(runtime) = &self.scripts
            {
                let fields = runtime.context_fields(page.source.kind.as_str(), "refresh");
                if fields.iter().any(|field| field.starts_with("text."))
                    && (!fields.iter().any(|field| field == "text.symbols")
                        || text.as_mut().is_none_or(|text| text.poll_outline_syntax()))
                {
                    refresh = true;
                }
            }
            if refresh {
                events.push((id, "refresh", Value::Null.into()));
            }
            if page.wake_at.is_some_and(|when| when <= now)
                || page
                    .git_worktree
                    .is_some_and(|published| git_worktree != Some(published))
            {
                page.wake_at = None;
                events.push((id, "tick", Value::Null.into()));
            }
        }
        drop(services);
        self.client_state
            .resources
            .updates
            .extend(file_badge_updates);
        for (id, name, argument) in events {
            if let Err(error) = self.dispatch_page_event(
                ResourceDispatch::BackgroundProjection(id),
                name,
                argument,
                None,
                None,
            ) {
                let generation = self.client_state.resources.active[&id].input.generation;
                self.client_state
                    .resources
                    .publish_error(id, generation, &error);
            }
        }
    }

    pub(crate) fn refresh_resource_projections(&mut self) {
        self.client_state.resources.cache.poll();
        let subscriptions = self
            .client_state
            .resources
            .active
            .iter()
            .filter(|(_, page)| {
                self.scripts.as_ref().is_some_and(|runtime| {
                    runtime.rebuilds_page_projection(page.source.kind.as_str())
                })
            })
            .map(|(&id, page)| (id, page.input.generation))
            .collect::<Vec<_>>();
        for (id, generation) in subscriptions {
            if let Err(error) = self.dispatch_page_event(
                ResourceDispatch::BackgroundProjection(id),
                "refresh",
                Value::Null,
                None,
                None,
            ) {
                self.client_state
                    .resources
                    .publish_error(id, generation, &error);
            }
        }
    }

    pub(crate) fn take_resource_publications(
        &mut self,
        suspend_projections: bool,
    ) -> impl Iterator<Item = (bool, ResourceUpdate)> {
        std::mem::take(&mut self.client_state.resources.updates)
            .into_iter()
            .filter(move |publication| !suspend_projections || !publication.replaceable)
            .map(move |mut publication| {
                let update = &mut publication.update;
                if update.output.workspace_search.is_some() {
                    update.output.selection = None;
                    if let Some(display) = &mut update.output.display {
                        display.rows.clear();
                    }
                } else if matches!(update.kind, ResourceUpdateKind::Page)
                    && let Some(page) = self
                        .client_state
                        .resources
                        .active
                        .get(&update.subscription_id)
                    && self.scripts.as_ref().is_some_and(|runtime| {
                        runtime.rebuilds_page_projection(page.source.kind.as_str())
                    })
                {
                    self.client_state.resources.cache.prepare(page, update);
                }
                (publication.replaceable, publication.update)
            })
    }

    #[cfg(test)]
    pub(crate) fn take_resource_updates(&mut self) -> Vec<ResourceUpdate> {
        self.take_resource_publications(false)
            .map(|(_, update)| update)
            .collect()
    }

    pub(crate) fn take_resource_invalidations(
        &mut self,
    ) -> Vec<(ResourceCacheInvalidation, PageCacheEntry)> {
        self.client_state.resources.cache.take_invalidated()
    }
}
