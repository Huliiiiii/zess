use anyhow::Result;
use serde_json::json;
use zess_git::{DiffRenderOptions, DiffSide, DiffSource};
use zess_plugin::{
    HostRequest, Navigation, PluginInput, PluginOutput, PreviewContent, PreviewLayout, PreviewPane,
};
use zess_services::QueryRequest;
use zess_ui::ColumnAlignment;

use super::{
    DiffRefresh, Event, GitOptions, GitView, LoadResult, Model, MutationState, Page, Services,
};
use crate::builtin::browser::PreviewQuery;

pub(super) struct PreviewUpdate<'a> {
    pub(super) services: &'a Services,
    pub(super) input: &'a PluginInput,
    pub(super) output: &'a mut PluginOutput,
    pub(super) view: &'a mut GitView,
    pub(super) model: &'a Model,
    pub(super) options: &'a GitOptions,
    pub(super) event: Event,
    pub(super) epoch: u64,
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
            ..
        } = self;
        let event = *event;
        let commit = model
            .commits
            .iter()
            .find(|commit| Some(commit.oid.as_str()) == primary);
        view.history.column_alignment = options.column_alignment;
        view.history
            .update(services, preview_event, input, commit, output)?;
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

    #[expect(
        clippy::too_many_lines,
        reason = "The staged and unstaged panes share their layout calculation and are published together once both sides are ready."
    )]
    fn changes(
        &mut self,
        primary: Option<&str>,
        preview_event: Event,
        refresh_diffs: bool,
    ) -> Result<()> {
        let Self {
            services,
            input,
            output,
            view,
            options,
            event,
            ..
        } = self;
        let event = *event;
        let Some((item_id, item)) =
            primary.and_then(|id| view.tree.item_path(id).map(|item| (id, item)))
        else {
            if matches!(view.diff_refresh, DiffRefresh::WaitingForStatus { .. }) {
                for browser in &mut view.diffs {
                    browser.defer(preview_event, input)?;
                }
                output.requests.push(HostRequest::PreviewPending);
                return Ok(());
            }
            return self.empty();
        };
        let path = item.path();
        view.browser.idle(services, event, input, output)?;
        let sides = [
            (DiffSide::Unstaged, "Unstaged"),
            (DiffSide::Staged, "Staged"),
        ]
        .map(|(side, header)| (side, header, view.tree.file_targets(item_id, Some(side))));
        let [(_, _, unstaged), (_, _, staged)] = &sides;
        let shared_file_header = matches!(
            (unstaged.as_slice(), staged.as_slice()),
            ([unstaged], [staged]) if unstaged == staged
        );
        let layout = PreviewLayout::Responsive { min_pane_width: 60 };
        let count = sides
            .iter()
            .filter(|(_, _, files)| !files.is_empty())
            .count();
        let mut areas = input
            .preview_area
            .map_or_else(Default::default, |area| layout.rectangles(area, count))
            .into_iter();
        let mut panes = Vec::new();
        for (browser, (side, header, files)) in view.diffs.iter_mut().zip(sides) {
            if matches!(view.diff_refresh, DiffRefresh::WaitingForStatus { .. }) {
                browser.defer(preview_event, input)?;
                continue;
            }
            let visible = !files.is_empty();
            let written_paths = match &output.git_worktree {
                Some(zess_git::GitWorktreeUpdate::Delta(delta))
                    if !delta.changed_comparisons.is_empty() =>
                {
                    Some(delta.changed_comparisons.as_slice())
                }
                _ => None,
            };
            let touched = written_paths.is_some_and(|paths| {
                files.iter().any(|file| {
                    paths.contains(&file.path)
                        || file
                            .original_path
                            .as_ref()
                            .is_some_and(|original| paths.contains(original))
                })
            });
            let query = visible.then(|| PreviewQuery {
                request: QueryRequest::DiffFiles {
                    source: DiffSource::Changes { side },
                    files,
                    render: DiffRenderOptions {
                        file_header: options.diff_file_header
                            && (!shared_file_header || side == DiffSide::Unstaged),
                        width: areas
                            .next()
                            .map(|area| area.width)
                            .filter(|width| *width > 0),
                        pager: options.diff_pager.clone(),
                    },
                },
                path: path.into(),
            });
            if touched || (refresh_diffs && written_paths.is_none()) {
                browser.invalidate(query.clone());
            }
            if let Some(pane) = browser.pane(
                services,
                preview_event,
                input,
                output,
                query,
                PreviewPane::View {
                    id: side.as_str().into(),
                    path: String::new(),
                    header: header.into(),
                    key_scope: Some("git-diff".into()),
                    loading: false,
                    content: PreviewContent::Diff {
                        text: String::new(),
                    },
                },
            )? && visible
            {
                panes.push(pane);
            }
        }
        if !panes.is_empty() && panes.iter().all(|pane| !pane.loading()) {
            let mut focus = false;
            for browser in &mut view.diffs {
                focus |= browser.take_focus_request();
            }
            if let DiffRefresh::LoadingDiffs {
                epoch,
                focus: requested_focus,
            } = &mut view.diff_refresh
            {
                focus |= requested_focus.take().is_some();
                view.diff_refresh = DiffRefresh::Current { epoch: *epoch };
            }
            output.requests.push(HostRequest::PreviewGroup {
                panes,
                layout,
                focus,
            });
        } else if !panes.is_empty() {
            let panes = panes
                .into_iter()
                .map(|pane| {
                    let PreviewPane::View { id, header, .. } = pane else {
                        unreachable!("Git diff browser produces view panes");
                    };
                    PreviewPane::Surface {
                        id,
                        path: path.into(),
                        header,
                        loading: true,
                        content: PreviewContent::Diff {
                            text: String::new(),
                        },
                    }
                })
                .collect();
            output.requests.push(HostRequest::PreviewGroup {
                panes,
                layout,
                focus: false,
            });
        } else {
            output.requests.push(HostRequest::PreviewPending);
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
            options,
            ..
        } = self;
        let Some((id, item)) =
            primary.and_then(|id| view.tree.item_path(id).map(|item| (id, item)))
        else {
            return self.empty();
        };
        let path = item.path();
        let query = Some(PreviewQuery {
            request: QueryRequest::DiffFiles {
                source: DiffSource::Commit {
                    commit: model.commit.clone(),
                },
                files: view.tree.file_targets(id, None),
                render: DiffRenderOptions {
                    file_header: options.diff_file_header,
                    width: input
                        .preview_area
                        .map(|area| area.width)
                        .filter(|width| *width > 0),
                    pager: options.diff_pager.clone(),
                },
            },
            path: path.into(),
        });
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
            epoch,
            ..
        } = self;
        let event = *event;
        if matches!(view.diff_refresh, DiffRefresh::LoadingDiffs { .. }) {
            view.diff_refresh = DiffRefresh::Current { epoch: *epoch };
        }
        for browser in &mut view.diffs {
            browser.idle(services, event, input, output)?;
        }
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
        let view = &mut *self.view;
        let model = self.model;
        let primary = match event {
            Event::Open | Event::Preview => command_primary.or(view_primary),
            _ => view_primary,
        };
        let preview_event = match event {
            Event::Open | Event::Preview if command_primary.is_none() => Event::Unknown,
            Event::Open if page != Page::History => Event::Preview,
            _ => event,
        };
        match &mut view.diff_refresh {
            DiffRefresh::WaitingForStatus { focus, .. }
            | DiffRefresh::LoadingDiffs { focus, .. } => {
                if preview_event == Event::Preview {
                    *focus = primary.map(str::to_owned);
                }
                if focus.as_deref() != primary || event == Event::ViewLeaving {
                    *focus = None;
                }
            }
            DiffRefresh::Current { .. } => {}
        }
        let refresh_diffs = matches!(view.diff_refresh, DiffRefresh::WaitingForStatus { .. })
            && event != Event::ViewLeaving
            && view.load.is_none()
            && matches!(model.mutation, MutationState::Idle { .. })
            && matches!(model.result, LoadResult::Ready | LoadResult::Partial);
        if refresh_diffs {
            let DiffRefresh::WaitingForStatus { epoch, focus } =
                std::mem::take(&mut view.diff_refresh)
            else {
                unreachable!();
            };
            view.diff_refresh = DiffRefresh::LoadingDiffs { epoch, focus };
        }
        match page {
            Page::Sidebar => unreachable!(),
            Page::History => self.history(preview_event, primary, view_primary, command_primary),
            Page::Changes => self.changes(primary, preview_event, refresh_diffs),
            Page::CommitFiles => self.commit_files(primary, preview_event),
        }
    }
}
