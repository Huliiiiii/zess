use super::*;
use zess_plugin::PreviewContent;

use zess_git::{DiffSource, DiffTarget};

use crate::builtin::browser::PreviewQuery;

impl PreviewQuery {
    pub(super) fn commit_diff(commit: &str, path: &str, files: Vec<DiffTarget>) -> Self {
        Self {
            request: QueryRequest::DiffFiles {
                source: DiffSource::Commit {
                    commit: commit.to_owned(),
                },
                files,
                render: None,
            },
            path: path.to_owned(),
        }
    }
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

#[derive(Default)]
pub(in crate::builtin) struct CommitFilesModel {
    pub(super) list: GitList,
    files: Vec<CommitFile>,
    commit: String,
    path_warning: Option<String>,
}

impl CommitFilesModel {
    fn publish_commit_files(&mut self, list: CommitFileList) {
        self.list.totals = match list.line_count_error {
            Some(error) => ChangeTotals::Failed(error.context("git.commit-files")),
            None => ChangeTotals::from_commit_files(&list.files),
        };
        self.files = list.files;
        self.path_warning = list.path_warning;
    }

    fn load_request(&mut self, event: Event, input: &PluginInput) -> Result<(QueryRequest, bool)> {
        let mut received_files = false;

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
                self.list.result = LoadResult::Ready;
                self.list.revision += 1;
            }
        }
        Ok((
            QueryRequest::CommitFiles {
                commit: self.commit.clone(),
            },
            received_files,
        ))
    }

    fn tree_files(&self) -> TreeFiles<'_> {
        let counts = if matches!(self.list.totals, ChangeTotals::Failed(_))
            || matches!(self.list.result, LoadResult::Failed(_))
        {
            LineCountState::Failed
        } else {
            LineCountState::Ready
        };
        TreeFiles::Commit(&self.files, counts)
    }
}

#[derive(Default)]
pub(in crate::builtin) struct CommitFilesView {
    tree: GitTree,
    browser: Browser,
    snapshot: Option<PendingSnapshot>,
}

impl ViewState for CommitFilesView {
    type Progress = ();

    fn cloned(&self) -> Self {
        Self {
            tree: self.tree.cloned(),
            browser: Browser::cloned(),
            snapshot: None,
        }
    }

    fn leave(&mut self) -> Option<OperationCompletion> {
        self.browser.leave();
        PendingSnapshot::cancel(&mut self.snapshot)
    }
}

impl CommitFilesView {
    fn preview(
        &mut self,
        services: &Services,
        input: &PluginInput,
        output: &mut PluginOutput,
        model: &CommitFilesModel,
        primary: Option<&str>,
        preview_event: Event,
    ) -> Result<()> {
        let event = Event::parse(&input.event);
        if let Some((id, item)) =
            primary.and_then(|id| self.tree.item_path(id).map(|item| (id, item)))
        {
            let query = Some(PreviewQuery::commit_diff(
                &model.commit,
                item.path(),
                self.tree.file_targets(id),
            ));
            self.browser
                .update(services, preview_event, input, output, query)?;
            if self.browser.pending() {
                output.requests.push(HostRequest::PreviewPending);
            }
        } else if matches!(model.list.result, LoadResult::Failed(_)) {
            self.browser.idle(services, event, input, output)?;
        } else {
            self.browser
                .show_content(services, event, input, output, "", || {
                    PreviewContent::Directory {
                        rows: Vec::new(),
                        column_alignment: ColumnAlignment::default(),
                    }
                })?;
        }
        Ok(())
    }
}

pub(in crate::builtin) type GitCommitFiles = GitListPage<CommitFilesModel>;

impl ListModel for CommitFilesModel {
    type View = CommitFilesView;

    fn update(
        &mut self,
        view: &mut GitView<Self::View>,
        services: &Services,
        options: &GitOptions,
        event: Event,
        input: &PluginInput,
        completions: &mut Vec<OperationCompletion>,
    ) -> Result<PluginOutput> {
        let mut output = PluginOutput::default();

        let (request, received_files) = self.load_request(event, input)?;
        if let Some(result) =
            view.load_list(&mut self.list, services, &request, input, &mut output)?
        {
            let QueryResult::CommitFiles(list) = result else {
                bail!("Git query returned another kind of result")
            };
            self.publish_commit_files(list);
        }
        view.state
            .tree
            .update(self.tree_files(), self.list.revision, &view.filter);
        output.selection = tree::navigate(
            &mut view.state.tree,
            event,
            input.selection.primary.as_deref(),
        );
        output.display = Some(view.display(
            &self.list,
            input,
            Display {
                header: format!("Commit › {}", &self.commit[..8.min(self.commit.len())]),
                rows: view.state.tree.rows(),
                rows_revision: Some(view.state.tree.rows_revision()),
                column_alignment: options.column_alignment,
                right_inset: 1,
                ..Display::default()
            },
            self.path_warning.as_deref(),
            received_files,
        ));
        if let Some(file) = tree::first_file(
            &output.display.as_ref().unwrap().rows,
            input.view_selection(),
        ) {
            output.selection = Some(file);
        }
        browser::reconcile(input, &mut output);
        let primary_id = output
            .selection
            .as_ref()
            .and_then(|selection| selection.primary.clone());

        tree::queue_yank(
            &view.state.tree,
            || Source::Commit(self.commit.clone()),
            &mut view.yanks,
            event,
            input,
            services,
            &mut output,
        )?;
        let view_primary = primary_id.as_deref();
        let command_primary = command_primary(event, input, &mut output, |id| {
            view.state.tree.item_path(id).is_some()
        });
        let (primary, preview_event) = preview_target(event, view_primary, command_primary);
        let preview_event = if preview_event == Event::Open {
            Event::Preview
        } else {
            preview_event
        };
        view.state
            .preview(services, input, &mut output, self, primary, preview_event)?;
        let edit = tree::edit(&view.state.tree, event, command_primary);
        SnapshotUpdate {
            services,
            input,
            output: &mut output,
            completions,
            event,
        }
        .run(
            &mut view.state.snapshot,
            &self.commit,
            view_primary,
            edit.as_ref(),
        );
        output.requests.push(HostRequest::ConfigurePreview {
            header: String::new(),
            key_scope: Some("git-commit-preview".into()),
        });
        Ok(output)
    }
}
