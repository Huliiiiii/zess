use anyhow::Result;
use serde_json::json;
use zess_git::{DiffSource, DiffTarget};
use zess_plugin::{HostRequest, Navigation, PluginInput, PluginOutput, PreviewContent};
use zess_services::QueryRequest;
use zess_ui::ColumnAlignment;

use super::{Event, GitOptions, GitView, LoadResult, Model, Page, Services};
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

pub(super) struct PreviewUpdate<'a> {
    pub(super) services: &'a Services,
    pub(super) input: &'a PluginInput,
    pub(super) output: &'a mut PluginOutput,
    pub(super) view: &'a mut GitView,
    pub(super) model: &'a Model,
    pub(super) options: &'a GitOptions,
    pub(super) event: Event,
}

impl PreviewUpdate<'_> {
    fn history(
        &mut self,
        preview_event: Event,
        primary: Option<&str>,
        view_primary: Option<&str>,
        command_primary: Option<&str>,
    ) -> Result<()> {
        let Self {
            services,
            event,
            input,
            output,
            view,
            model,
            options,
        } = self;
        let event = *event;
        let commit = model
            .commits
            .iter()
            .find(|commit| Some(commit.oid.as_str()) == primary);
        view.history.column_alignment = options.column_alignment;
        view.history.update(
            &mut view.browser,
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
        if !matches!(model.result, LoadResult::Failed(_)) {
            let display = output.display.as_mut().unwrap();
            display.status = view.history.status(view_primary, display.loading);
        }
        if matches!(event, Event::Open | Event::Edit)
            && let Some(oid) = command_primary
        {
            let files = view.history.files(oid);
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

    fn commit_files(&mut self, primary: Option<&str>, preview_event: Event) -> Result<()> {
        let Self {
            services,
            input,
            output,
            view,
            model,
            ..
        } = self;
        let Some((id, item)) =
            primary.and_then(|id| view.tree.item_path(id).map(|item| (id, item)))
        else {
            return self.empty();
        };
        let query = Some(PreviewQuery::commit_diff(
            &model.commit,
            item.path(),
            view.tree.file_targets(id),
        ));
        view.browser
            .update(services, preview_event, input, output, query)?;
        if view.browser.pending() {
            output.requests.push(HostRequest::PreviewPending);
        }
        Ok(())
    }

    fn empty(&mut self) -> Result<()> {
        let Self {
            services,
            input,
            output,
            view,
            model,
            event,
            ..
        } = self;
        let event = *event;
        if matches!(model.result, LoadResult::Failed(_)) {
            view.browser.idle(services, event, input, output)?;
        } else {
            view.browser
                .show_content(services, event, input, output, "", || {
                    PreviewContent::Directory {
                        rows: Vec::new(),
                        column_alignment: ColumnAlignment::default(),
                    }
                })?;
        }
        Ok(())
    }

    pub(super) fn run(
        &mut self,
        page: Page,
        view_primary: Option<&str>,
        command_primary: Option<&str>,
    ) -> Result<()> {
        let event = self.event;
        let primary = match event {
            Event::Open | Event::Preview | Event::ShowCommitDiff => {
                command_primary.or(view_primary)
            }
            _ => view_primary,
        };
        let preview_event = match event {
            Event::Open | Event::Preview | Event::ShowCommitDiff if command_primary.is_none() => {
                Event::Unknown
            }
            Event::Open if page != Page::History => Event::Preview,
            _ => event,
        };
        match page {
            Page::Sidebar => unreachable!(),
            Page::History => self.history(preview_event, primary, view_primary, command_primary),
            Page::CommitFiles => self.commit_files(primary, preview_event),
        }
    }
}
