use super::*;
use zess_git::{CommitLog, PushStatus};
use zess_plugin::Navigation;
use zess_ui::LabelHighlight;

#[derive(Default)]
pub(in crate::builtin) struct HistoryModel {
    pub(super) log: CommitLog,
    pub(super) list: GitList,
}

impl HistoryModel {
    fn rows(&self, filter: &PathFilter) -> Vec<DisplayRow> {
        self.log
            .commits
            .iter()
            .filter_map(|commit| {
                let short = &commit.oid[..8.min(commit.oid.len())];
                let title = commit.message.lines().next().unwrap_or("");
                let text = format!("{short} {title}");
                filter.is_match(&text).then(|| DisplayRow {
                    id: commit.oid.clone(),
                    style: "ui.background".into(),
                    matches: filter.match_ranges(&text),
                    highlight: match commit.push {
                        PushStatus::Unknown => None,
                        PushStatus::Unpushed => Some("git.unpushed"),
                        PushStatus::Pushed => Some("git.pushed"),
                    }
                    .map(|style| LabelHighlight {
                        range: 0..short.len(),
                        style: style.into(),
                    }),
                    text,
                    ..DisplayRow::default()
                })
            })
            .collect()
    }
}

#[derive(Default)]
pub(in crate::builtin) struct HistoryView {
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

pub(in crate::builtin) type GitHistory = GitListPage<HistoryModel>;

impl ListModel for HistoryModel {
    type View = HistoryView;

    fn update(
        &mut self,
        view: &mut GitView<Self::View>,
        services: &Services,
        options: &GitOptions,
        event: Event,
        input: &PluginInput,
        _completions: &mut Vec<OperationCompletion>,
    ) -> Result<PluginOutput> {
        let mut output = PluginOutput::default();

        let request = QueryRequest::Log {};
        if let Some(result) =
            view.load_list(&mut self.list, services, &request, input, &mut output)?
        {
            let QueryResult::Log(log) = result else {
                bail!("Git query returned another kind of result")
            };
            self.log = log;
            self.list.totals = ChangeTotals::default();
        }
        let rows = self.rows(&view.filter);
        if event == Event::FilterChanged {
            output.selection = Some(browser::single(rows.first().map(|row| row.id.clone())));
        }
        output.display = Some(view.display(
            &self.list,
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
        let primary_id = output
            .selection
            .as_ref()
            .and_then(|selection| selection.primary.clone());

        let view_primary = primary_id.as_deref();
        let command_primary = command_primary(event, input, &mut output, |id| {
            self.log.commits.iter().any(|commit| commit.oid == id)
        });
        let (primary, preview_event) = preview_target(event, view_primary, command_primary);
        let commit = self
            .log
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
            &mut output,
        )?;
        if event == Event::YankCommit
            && let Some(oid) = command_primary
        {
            view.yanks.queue_value(input, oid.to_owned(), &mut output)?;
        }
        if !matches!(self.list.result, LoadResult::Failed(_)) {
            let display = output.display.as_mut().unwrap();
            display.status = view.state.history.status(view_primary, display.loading);
            let CommitLog { ahead, behind, .. } = self.log;
            if ahead > 0 || behind > 0 {
                display.status_data = json!({"git": {"ahead": ahead, "behind": behind}});
            }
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
        Ok(output)
    }
}
