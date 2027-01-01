use std::{fmt::Write, time::Instant};

use anyhow::{Context, Result, bail};
use zess_git::{Commit, CommitFileList, DiffTarget, LineStats, PushStatus};
use zess_plugin::{
    HostRequest, PluginInput, PluginOutput, PreviewContent, PreviewLayout, PreviewPane,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::{ColumnAlignment, DisplayRow};

use super::{
    ChangeTotals, Event, Services, Task,
    tree::{TreeFile, line_stats_cells},
};
use crate::builtin::{
    browser::{Browser, PreviewQuery},
    schedule::{NavigationDebounce, QueryState},
};

#[cfg(test)]
mod tests;

struct HistorySummary {
    commit: String,
    push: PushStatus,
    info: Vec<DisplayRow>,
    summary: Vec<DisplayRow>,
    files: Option<CommitFileList>,
    totals: ChangeTotals,
}

impl HistorySummary {
    fn from_files(oid: String, commit: Option<&Commit>, list: CommitFileList) -> Self {
        let totals = if list.line_count_error.is_some() {
            ChangeTotals::Unavailable
        } else {
            ChangeTotals::from_commit_files(&list.files)
        };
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
                write!(summary.text, ", {} binary {label}", counts.unknown_files)
                    .expect("the binary file count should format into a String");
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
                text: format!("{error:#}"),
                style: "error".into(),
                ..DisplayRow::default()
            });
        }
        summary_rows.push(DisplayRow::default());
        for file in files {
            let file = TreeFile::Committed(file);
            let path = file.original_path().map_or_else(
                || file.path().to_owned(),
                |original| format!("{original} → {}", file.path()),
            );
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
                prefix: file.status_prefix(),
                cells,
                style: file.style().into(),
                ..DisplayRow::default()
            });
        }
        Self {
            commit: oid,
            push: commit.map_or(PushStatus::Unknown, |commit| commit.push),
            info: Self::commit_info(commit),
            summary: summary_rows,
            files: Some(list),
            totals,
        }
    }

    fn failed(oid: String, commit: Option<&Commit>, error: &anyhow::Error) -> Self {
        Self {
            commit: oid,
            push: commit.map_or(PushStatus::Unknown, |commit| commit.push),
            info: Self::commit_info(commit),
            summary: vec![DisplayRow {
                text: format!("{error:#}"),
                style: "error".into(),
                ..DisplayRow::default()
            }],
            files: None,
            totals: ChangeTotals::Unavailable,
        }
    }

    fn commit_info(commit: Option<&Commit>) -> Vec<DisplayRow> {
        commit.map_or_else(Default::default, |commit| {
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
            ];
            match commit.push {
                PushStatus::Pushed => {}
                PushStatus::Unpushed => rows.push(DisplayRow {
                    text: "Push:   Not pushed".into(),
                    style: "git.unpushed".into(),
                    ..DisplayRow::default()
                }),
                PushStatus::Unknown => rows.push(DisplayRow {
                    text: "Push:   Cannot determine status from local refs".into(),
                    style: "comment".into(),
                    ..DisplayRow::default()
                }),
            }
            rows.push(DisplayRow::default());
            rows.extend(commit.message.lines().map(|line| DisplayRow {
                text: line.to_owned(),
                ..DisplayRow::default()
            }));
            rows
        })
    }
}

#[derive(Default, PartialEq)]
enum Presentation {
    #[default]
    Summary,
    FocusSummary,
    OpenDiff,
    Diff,
}

#[derive(Default)]
pub(super) struct HistoryPreview {
    pub(super) column_alignment: ColumnAlignment,
    published_alignment: ColumnAlignment,
    state: QueryState<String>,
    navigation: NavigationDebounce,
    published: Option<HistorySummary>,
    source_loading: bool,
    presentation: Presentation,
}

impl HistoryPreview {
    pub(super) fn status(&self, selected: Option<&str>, loading: bool) -> serde_json::Value {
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

    pub(super) fn files(&self, commit: &str) -> Option<&CommitFileList> {
        self.published
            .as_ref()
            .filter(|summary| summary.commit == commit)
            .and_then(|summary| summary.files.as_ref())
    }

    fn diff_preview(&self, oid: &str, output: &mut PluginOutput) -> Option<(PreviewQuery, String)> {
        let list = self.files(oid)?;
        if list.files.is_empty() {
            output.requests.push(HostRequest::Message {
                text: list
                    .path_warning
                    .clone()
                    .unwrap_or_else(|| "No file changes to display".into()),
            });
            return None;
        }
        let files = list
            .files
            .iter()
            .map(|file| DiffTarget {
                path: file.path.clone(),
                original_path: file.original_path.clone(),
            })
            .collect();
        Some((
            PreviewQuery::commit_diff(oid, oid, files),
            list.path_warning.clone().unwrap_or_default(),
        ))
    }

    pub(super) fn update(
        &mut self,
        browser: &mut Browser,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
    ) -> Result<()> {
        let Some((query, header)) =
            self.advance(services, event, input, commit, output, Instant::now())?
        else {
            return browser.idle(services, event, input, output);
        };
        let event = if self.presentation == Presentation::OpenDiff {
            self.presentation = Presentation::Diff;
            Event::Preview
        } else {
            event
        };
        let pane = PreviewPane::View {
            id: "commit-diff".into(),
            path: String::new(),
            header,
            key_scope: Some("git-commit-preview".into()),
            loading: false,
            content: PreviewContent::Diff {
                text: String::new(),
            },
        };
        if let Some(pane) = browser.pane(services, event, input, output, Some(query), pane)?
            && !pane.loading()
        {
            output.requests.push(HostRequest::PreviewGroup {
                panes: vec![pane],
                layout: PreviewLayout::Rows,
                focus: browser.take_focus_request(),
            });
        } else {
            output.requests.push(HostRequest::PreviewPending);
        }
        Ok(())
    }

    fn advance(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
        now: Instant,
    ) -> Result<Option<(PreviewQuery, String)>> {
        if event == Event::ViewLeaving {
            self.state = QueryState::default();
            self.navigation = NavigationDebounce::default();
            self.presentation = Presentation::Summary;
            return Ok(None);
        }
        let navigation_deadline = self.navigation.update(event, input, now)?;
        let preview_deadline = match event {
            Event::Preview | Event::ShowCommitDiff | Event::ViewEntered | Event::Refresh => {
                Some(now)
            }
            _ => navigation_deadline,
        };
        let selected = commit.map(|commit| commit.oid.as_str());
        let loading = output
            .display
            .as_ref()
            .is_some_and(|display| display.loading);
        let selection_changed = self.state.query().map(String::as_str) != selected;
        let mut changed = selection_changed;
        if event == Event::ShowCommitDiff && selected.is_some() {
            self.presentation = Presentation::OpenDiff;
        } else if event == Event::Preview {
            self.presentation = Presentation::FocusSummary;
        } else if changed || navigation_deadline.is_some() {
            changed |= self.presentation != Presentation::Summary;
            self.presentation = Presentation::Summary;
        }
        if selection_changed || event == Event::Refresh {
            self.state = if let Some(commit) = selected {
                QueryState::Waiting {
                    query: commit.to_owned(),
                    ready_at: if let Some(ready_at) = preview_deadline {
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
        if selected.is_none() && !loading && self.published.take().is_some() {
            changed = true;
        }
        if let Some(ready_at) = navigation_deadline
            && ready_at > now
        {
            self.state.defer(ready_at);
        }
        if let QueryState::Waiting { ready_at, .. } = &mut self.state
            && let Some(deadline) = preview_deadline
        {
            *ready_at = deadline;
        }
        changed |= self.source_loading != loading;
        self.source_loading = loading;
        changed |= self.poll(services, commit, now)?;
        if let Some(summary) = &mut self.published
            && let Some(commit) = commit
            && summary.commit == commit.oid
            && summary.push != commit.push
        {
            summary.push = commit.push;
            summary.info = HistorySummary::commit_info(Some(commit));
            changed = true;
        }
        let loading = !matches!(self.state, QueryState::Idle { .. });
        if matches!(
            self.presentation,
            Presentation::OpenDiff | Presentation::Diff
        ) && !loading
        {
            if let Some(diff) = selected.and_then(|oid| self.diff_preview(oid, output)) {
                return Ok(Some(diff));
            }
            self.presentation = Presentation::Summary;
            changed = true;
        }
        if changed
            || self.column_alignment != self.published_alignment
            || matches!(
                event,
                Event::Init | Event::ViewEntered | Event::ViewCloned | Event::Preview
            )
        {
            self.published_alignment = self.column_alignment;
            let focus = self.presentation == Presentation::FocusSummary;
            if focus && !loading {
                self.presentation = Presentation::Summary;
            }
            self.publish(output, loading, focus);
        }
        if let Some(after_ms) = self.state.next_poll_delay(now) {
            output.requests.push(HostRequest::Schedule { after_ms });
        }
        Ok(None)
    }

    fn poll(&mut self, services: &Services, commit: Option<&Commit>, now: Instant) -> Result<bool> {
        let mut changed = false;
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
                    Some(HistorySummary::from_files(query.clone(), commit, list))
                }
                Ok(Some(_)) => bail!("commit summary query returned another kind of result"),
                Ok(None) => None,
                Err(error) => Some(HistorySummary::failed(query.clone(), commit, &error)),
            };
            if let Some(summary) = summary {
                self.published = Some(summary);
                self.state = QueryState::Idle {
                    query: Some(query.clone()),
                };
                changed = true;
            }
        }
        Ok(changed)
    }

    fn publish(&self, output: &mut PluginOutput, loading: bool, focus: bool) {
        let path = self
            .published
            .as_ref()
            .map_or_else(Default::default, |summary| summary.commit.clone());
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
                            .map_or_else(Default::default, |summary| summary.info.clone()),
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
                            .map_or_else(Default::default, |summary| summary.summary.clone()),
                        column_alignment: self.column_alignment,
                    },
                },
            ],
            layout: PreviewLayout::Rows,
            focus,
        });
    }
}
