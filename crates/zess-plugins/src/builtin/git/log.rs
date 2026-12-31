use super::*;
use zess_plugin::Navigation;

#[derive(Default)]
pub(super) struct HistoryModel {
    pub(super) commits: Vec<Commit>,
    pub(super) list: GitList,
}

impl HistoryModel {
    fn rows(&self, filter: &PathFilter) -> Vec<DisplayRow> {
        self.commits
            .iter()
            .filter_map(|commit| {
                let text = format!(
                    "{} {}",
                    &commit.oid[..8.min(commit.oid.len())],
                    commit.message.lines().next().unwrap_or("")
                );
                filter.is_match(&text).then(|| DisplayRow {
                    id: commit.oid.clone(),
                    matches: filter.match_ranges(&text),
                    text,
                    ..DisplayRow::default()
                })
            })
            .collect()
    }
}

#[derive(Default)]
pub(super) struct HistoryView {
    pub(super) history: HistoryPreview,
    pub(super) browser: Browser,
}

impl ViewState for HistoryView {
    type Progress = ();

    fn cloned(&self) -> Self {
        Self {
            browser: Browser::cloned(),
            ..Self::default()
        }
    }

    fn leave(&mut self) -> Option<OperationCompletion> {
        self.browser.leave();
        None
    }
}

pub(in crate::builtin) struct GitHistory {
    services: Services,
    pub(super) models: BTreeMap<BufferId, HistoryModel>,
    pub(super) views: Views<HistoryView>,
}

impl GitHistory {
    pub(in crate::builtin) const fn new(services: Services) -> Self {
        Self {
            services,
            models: BTreeMap::new(),
            views: Views::new(),
        }
    }

    fn update_selection(
        services: &Services,
        view: &mut GitView<HistoryView>,
        model: &HistoryModel,
        options: &GitOptions,
        input: &PluginInput,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let event = Event::parse(&input.event);
        let primary_id = output
            .selection
            .as_ref()
            .and_then(|selection| selection.primary.clone());

        let view_primary = primary_id.as_deref();
        let command_primary = command_primary(event, input, output, |id| {
            model.commits.iter().any(|commit| commit.oid == id)
        });
        let (primary, preview_event) = preview_target(event, view_primary, command_primary);
        let commit = model
            .commits
            .iter()
            .find(|commit| Some(commit.oid.as_str()) == primary);
        view.state.history.column_alignment = options.column_alignment;
        view.state.history.update(
            &mut view.state.browser,
            services,
            preview_event,
            input,
            commit,
            output,
        )?;
        if event == Event::YankCommit
            && let Some(oid) = command_primary
        {
            view.yanks.queue_value(input, oid.to_owned(), output)?;
        }
        if !matches!(model.list.result, LoadResult::Failed(_)) {
            let display = output.display.as_mut().unwrap();
            display.status = view.state.history.status(view_primary, display.loading);
        }
        if matches!(event, Event::Open | Event::Edit)
            && let Some(oid) = command_primary
        {
            let files = view.state.history.files(oid);
            output.requests.push(HostRequest::Navigate {
                navigation: Navigation::Push {
                    focus: false,
                    kind: "git-commit-files".into(),
                    argument: json!({
                        "commit": oid,
                        "files": files.map(|list| &list.files),
                        "path_warning": files.and_then(|list| list.path_warning.as_ref()),
                        "line_count_error": files
                            .and_then(|list| list.line_count_error.as_ref())
                            .map(zess_error::ErrorReport::capture),
                    }),
                },
            });
        }
        Ok(())
    }
}

impl BufferPlugin for GitHistory {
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
        let mut output = PluginOutput::default();

        let request = QueryRequest::Log {};
        if event == Event::ViewLeaving {
            view.leave(completions);
        }
        if let Some(result) = view.load_list(
            &mut model.list,
            &self.services,
            &request,
            input,
            &mut output,
        )? {
            let QueryResult::Log { commits } = result else {
                bail!("Git query returned another kind of result")
            };
            model.commits = commits;
            model.list.totals = ChangeTotals::default();
        }
        let rows = model.rows(&view.filter);
        if event == Event::FilterChanged {
            output.selection = Some(browser::single(rows.first().map(|row| row.id.clone())));
        }
        output.display = Some(view.display(
            &model.list,
            input,
            Display {
                rows,
                column_alignment: ColumnAlignment::All,
                ..Display::default()
            },
            None,
            false,
        ));
        browser::reconcile(input, &mut output);
        Self::update_selection(&self.services, view, model, &options, input, &mut output)?;

        view.finish(&self.services, event, &mut output);
        Ok(output)
    }
}
