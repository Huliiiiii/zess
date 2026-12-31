use super::*;

#[derive(Default)]
pub(super) struct SidebarModel {
    pub(super) list: GitList,
    pub(super) worktree: Option<Arc<GitWorktreeSnapshot>>,
    pub(super) mutation: MutationState,
}

impl SidebarModel {
    pub(super) fn entries(&self) -> &[GitEntry] {
        self.worktree
            .as_ref()
            .map_or(&[], |snapshot| snapshot.entries.as_slice())
    }

    pub(super) fn item_source_revision(&self) -> Option<ItemSourceRevision> {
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
        self.list.result = match snapshot.line_counts {
            GitLineCountPhase::Pending => LoadResult::Partial,
            GitLineCountPhase::Complete | GitLineCountPhase::Failed => LoadResult::Ready,
        };
        self.list.totals = match snapshot.line_counts {
            GitLineCountPhase::Complete => ChangeTotals::from_files(
                snapshot
                    .entries
                    .iter()
                    .map(|entry| (entry.path.as_str(), entry.line_stats)),
            ),
            GitLineCountPhase::Pending | GitLineCountPhase::Failed => ChangeTotals::Unavailable,
        };
        self.worktree = Some(snapshot.clone());
        self.list.revision += 1;
        true
    }
}

#[derive(Default)]
pub(super) struct SidebarView {
    tree: GitTree,
    published_worktree: Option<Arc<GitWorktreeSnapshot>>,
    pub(super) mutation: MutationIntent,
}

impl ViewState for SidebarView {
    type Progress = StatusRefresh;

    fn cloned(&self) -> Self {
        Self {
            tree: self.tree.cloned(),
            ..Self::default()
        }
    }

    fn leave(&mut self) -> Option<OperationCompletion> {
        std::mem::take(&mut self.mutation).cancel()
    }
}

pub(super) struct StatusRefresh {
    pub(super) epoch: u64,
    pub(super) comparison_paths: Option<BTreeSet<String>>,
    pub(super) comparison_scan: Option<GitStatusRevision>,
}

impl StatusRefresh {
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

impl GitView<SidebarView> {
    fn publish_worktree(
        &mut self,
        model: &SidebarModel,
        services: &Services,
        output: &mut PluginOutput,
    ) {
        if let Some(snapshot) = &model.worktree {
            let previous = self.state.published_worktree.as_ref();
            if previous.is_none_or(|base| !Arc::ptr_eq(snapshot, base)) {
                output.git_worktree = Some(
                    previous
                        .and_then(|base| services.borrow().git_worktree_delta(snapshot, base))
                        .map_or_else(
                            || GitWorktreeUpdate::Snapshot((**snapshot).clone()),
                            GitWorktreeUpdate::Delta,
                        ),
                );
                self.state.published_worktree = Some(snapshot.clone());
                output.changed = true;
            }
        }
    }

    fn poll_load(
        &mut self,
        model: &mut SidebarModel,
        services: &Services,
        request: &QueryRequest,
        output: &mut PluginOutput,
    ) -> Result<Option<HostRequest>> {
        let mut comparison_refresh = None;
        if let Some(load) = &mut self.load {
            let result = load.task.poll();
            match result {
                Ok(Some(result)) => {
                    let QueryResult::Status {
                        snapshot,
                        line_count_error,
                    } = result
                    else {
                        bail!("Git query returned another kind of result")
                    };
                    model.adopt_worktree(services);
                    if model
                        .worktree
                        .as_ref()
                        .is_some_and(|current| current.scan == snapshot.scan)
                    {
                        if let Some(error) = line_count_error {
                            model.list.totals =
                                ChangeTotals::Failed(error.context(request.operation()));
                        }
                        comparison_refresh = load
                            .progress
                            .comparison_refresh(snapshot.scan, &model.mutation);
                    }

                    model.list.published_generation = load.generation;
                    self.load = None;

                    model.mutation.status_settled();
                    model.list.revision += 1;
                    output.changed = true;
                }
                Ok(None) => {
                    if let Some(progress) = load.task.status_progress()? {
                        model.adopt_worktree(services);
                        if model
                            .worktree
                            .as_ref()
                            .is_some_and(|current| current.scan == progress.scan)
                        {
                            comparison_refresh = load
                                .progress
                                .comparison_refresh(progress.scan, &model.mutation);
                        }
                        model.list.published_generation = load.generation;
                        load.published_revision = model.list.revision;
                        output.changed = true;
                    }
                }
                Err(error) => {
                    let generation = load.generation;
                    self.load = None;
                    model
                        .list
                        .load_failed(generation, error.context(request.operation()));
                    model.mutation.status_settled();
                    output.changed = true;
                }
            }
        }
        Ok(comparison_refresh)
    }

    fn refresh_status(
        &mut self,
        model: &mut SidebarModel,
        services: &Services,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<Option<HostRequest>> {
        let event = Event::parse(&input.event);
        let request = QueryRequest::Status {};
        if event == Event::FilterChanged {
            let query = input.query.as_ref().context("Filter query is required")?;

            self.filter = PathFilter::compile(query, Case::Sensitive)?;
        }

        let stale_paths = if self.load.as_ref().is_some_and(|load| {
            load.is_stale(&model.list) || load.progress.epoch != model.mutation.epoch()
        }) {
            self.load
                .take()
                .and_then(|load| load.progress.comparison_paths)
        } else {
            None
        };
        if self.should_reload(&request, event, input, &model.list, output)
            || (event != Event::ViewLeaving
                && self.load.is_none()
                && matches!(model.mutation, MutationState::RefreshingStatus { .. }))
        {
            let comparison_paths = if event == Event::Refresh {
                serde_json::from_value::<Vec<String>>(input.argument.clone())
                    .ok()
                    .map(|paths| {
                        let mut combined = self
                            .load
                            .take()
                            .and_then(|load| load.progress.comparison_paths)
                            .or(stale_paths)
                            .unwrap_or_default();
                        combined.extend(paths);
                        combined
                    })
            } else {
                stale_paths
            };
            self.start_load(
                &mut model.list,
                services,
                &request,
                StatusRefresh {
                    epoch: model.mutation.epoch(),
                    comparison_paths,
                    comparison_scan: None,
                },
                output,
            );
            if self.load.is_none() {
                model.mutation.status_settled();
            }
        }
        self.poll_load(model, services, &request, output)
    }

    fn project(
        &mut self,
        model: &SidebarModel,
        event: Event,
        input: &PluginInput,
        output: &mut PluginOutput,
        options: &GitOptions,
    ) {
        let tree = &mut self.state.tree;
        tree.update(
            TreeFiles::Sidebar(model.entries()),
            model.list.revision,
            &self.filter,
        );
        let primary = input.view_selection().primary.as_deref();
        if let Some(primary) = primary {
            if event == Event::Select {
                tree.reveal(primary);
            }
            if event != Event::FilterChanged
                && tree.item_path(primary).is_none()
                && let Some(ItemPath::File(path)) = ItemPath::parse(primary)
                && let Some(id) = tree.sidebar_file_near(path)
            {
                tree.reveal(&id);
                output.selection = Some(browser::single(Some(id)));
            }
        }

        if output.selection.is_none() {
            output.selection = tree::navigate(tree, event, input.selection.primary.as_deref());
        }
        let rows = tree.rows();
        let snapshot = model.worktree.as_ref();
        let loading =
            snapshot.is_some_and(|snapshot| snapshot.line_counts == GitLineCountPhase::Pending);
        let path_warning = snapshot.and_then(|snapshot| snapshot.path_warning.as_deref());
        output.display = Some(self.display(
            &model.list,
            input,
            Display {
                rows,
                column_alignment: options.column_alignment,
                loading,
                ..Display::default()
            },
            path_warning,
            false,
        ));
        output.item_source_revision = model.item_source_revision();
        let selection = output
            .selection
            .as_ref()
            .unwrap_or_else(|| input.view_selection());
        if let Some(file) = tree::first_file(&output.display.as_ref().unwrap().rows, selection) {
            output.selection = Some(file);
        }
        browser::reconcile(input, output);
    }

    fn finish_status(
        &mut self,
        model: &SidebarModel,
        services: &Services,
        event: Event,
        output: &mut PluginOutput,
    ) {
        let display = output.display.as_mut().unwrap();

        if let MutationState::Writing { epoch, mutation } = &model.mutation {
            display.loading = true;
            display.status["git"]["write_epoch"] = (*epoch).into();
            if let Some(command) = mutation.task.command() {
                display.status["git"]["write_command"] = command.into();
            }
        }

        let schedule_status = display.loading && self.load.is_none();
        self.finish(services, event, output);
        if schedule_status {
            output.requests.push(HostRequest::Schedule { after_ms: 50 });
        }
    }
}

pub(in crate::builtin) struct GitSidebar {
    pub(super) services: Services,
    pub(super) models: BTreeMap<BufferId, SidebarModel>,
    pub(super) views: Views<SidebarView>,
    detached_mutations: Vec<RunningMutation>,
    completed_mutations: Vec<PluginOutput>,
}

impl GitSidebar {
    pub(in crate::builtin) const fn new(services: Services) -> Self {
        Self {
            services,
            models: BTreeMap::new(),
            views: Views::new(),
            detached_mutations: Vec::new(),
            completed_mutations: Vec::new(),
        }
    }
}

impl BufferPlugin for GitSidebar {
    fn page_data_source(&self) -> PageDataSource {
        PageDataSource::WorktreeChanges
    }

    fn validate_view_options(&self, options: &Value) -> Result<()> {
        GitOptions::parse(options).map(|_| ())
    }

    fn poll_operations(&mut self) -> Vec<PluginOutput> {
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
        outputs.extend(self.views.poll(&self.services));
        outputs
    }

    fn remove_buffer_view(&mut self, buffer: BufferId, view: ViewId) {
        self.views.remove_buffer_view(buffer, view);
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.remove_matching(|_, view| view == id);
    }

    fn remove_buffer(&mut self, id: BufferId) {
        if let Some(model) = self.models.remove(&id)
            && let MutationState::Writing { mutation, .. } = model.mutation
        {
            self.detached_mutations.push(mutation);
        }

        self.views.remove_matching(|buffer, _| buffer == id);
    }

    fn update(&mut self, input: &PluginInput, host: &mut dyn PluginHost) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        let (view, completions) = self.views.enter(event, input);
        let options = view.options.resolve(&input.options, GitOptions::parse)?;
        let model = self.models.entry(input.buffer_id).or_default();
        let mut output = PluginOutput::default();

        if let Some(completion) = model.mutation.poll(&self.services) {
            // View requests can fail independently of the completed write.
            self.completed_mutations.push(completion);
            output.changed = true;
        }
        let mut comparison_refresh = None;
        output.changed |= model.adopt_worktree(&self.services);
        if let MutationState::RefreshingStatus {
            checkpoint: Some(_),
            paths,
            ..
        } = &model.mutation
        {
            if paths.is_none() {
                comparison_refresh = Some(HostRequest::RefreshGitComparisons { paths: None });
            }
            model.mutation.status_settled();
        }

        // A later status publication can change which files a directory contains.
        let mutation = view.state.mutation.capture(event, input, model);
        if event == Event::ViewLeaving {
            view.leave(completions);
        }
        comparison_refresh = view
            .refresh_status(model, &self.services, input, &mut output)?
            .or(comparison_refresh);
        view.project(model, event, input, &mut output, &options);
        view.publish_worktree(model, &self.services, &mut output);
        if let Some(request) = comparison_refresh {
            output.requests.push(request);
        }

        tree::queue_yank(
            &view.state.tree,
            || Source::Worktree,
            &mut view.yanks,
            event,
            input,
            &self.services,
            &mut output,
        )?;
        let command_primary = command_primary(event, input, &mut output, |id| {
            view.state.tree.item_path(id).is_some()
        });
        let edit = tree::edit(&view.state.tree, event, command_primary);
        if let Some(edit) = edit {
            output.requests.push(HostRequest::OpenWorktreeSource {
                path: edit.path.into(),
                line: 0,
                presentation: edit.presentation,
            });
        }
        finish_mutation_update(
            view,
            model,
            mutation,
            &self.services,
            &mut output,
            completions,
            host,
        )?;

        view.finish_status(model, &self.services, event, &mut output);
        Ok(output)
    }
}
