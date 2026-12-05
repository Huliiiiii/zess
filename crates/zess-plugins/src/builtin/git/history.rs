use std::time::Instant;

use anyhow::{Context, Result, bail};
use zess_git::{Commit, CommitFileList, LineStats};
use zess_plugin::{
    HostRequest, PluginInput, PluginOutput, PreviewContent, PreviewLayout, PreviewPane,
};
use zess_services::{QueryRequest, QueryResult};
use zess_ui::{ColumnAlignment, DisplayRow};

use super::{
    ChangeTotals, Event, Services, Task,
    tree::{TreeFile, line_stats_cells},
};
use crate::builtin::schedule::{NavigationDebounce, QueryState};

#[cfg(test)]
mod tests;

struct HistorySummary {
    commit: String,
    info: Vec<DisplayRow>,
    summary: Vec<DisplayRow>,
    files: Option<CommitFileList>,
    totals: ChangeTotals,
}

#[derive(Default)]
pub(super) struct HistoryPreview {
    pub(super) column_alignment: ColumnAlignment,
    published_alignment: ColumnAlignment,
    state: QueryState<String>,
    navigation: NavigationDebounce,
    published: Option<HistorySummary>,
    source_loading: bool,
    focus_on_ready: bool,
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

    pub(super) fn update(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
    ) -> Result<()> {
        self.advance(services, event, input, commit, output, Instant::now())
    }

    fn advance(
        &mut self,
        services: &Services,
        event: Event,
        input: &PluginInput,
        commit: Option<&Commit>,
        output: &mut PluginOutput,
        now: Instant,
    ) -> Result<()> {
        if event == Event::ViewLeaving {
            self.state = QueryState::default();
            self.navigation = NavigationDebounce::default();
            self.focus_on_ready = false;
            return Ok(());
        }
        let ready_at = self.navigation.update(event, input, now)?;
        let selected = commit.map(|commit| commit.oid.as_str());
        let loading = output
            .display
            .as_ref()
            .is_some_and(|display| display.loading);
        let mut changed = self.state.query().map(String::as_str) != selected;
        if changed || (ready_at.is_some() && event != Event::Preview) {
            self.focus_on_ready = false;
        }
        if changed || event == Event::Refresh {
            self.state = if let Some(commit) = selected {
                QueryState::Waiting {
                    query: commit.to_owned(),
                    ready_at: if matches!(
                        event,
                        Event::Preview | Event::ViewEntered | Event::Refresh
                    ) {
                        now
                    } else if let Some(ready_at) = ready_at {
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
        if selected.is_none() && !loading {
            if self.published.take().is_some() {
                changed = true;
            }
        }
        if let Some(ready_at) = ready_at
            && ready_at > now
        {
            self.state.defer(ready_at);
        }
        if let QueryState::Waiting {
            ready_at: deadline, ..
        } = &mut self.state
        {
            if matches!(event, Event::Preview | Event::ViewEntered | Event::Refresh) {
                *deadline = now;
            } else if let Some(ready_at) = ready_at {
                *deadline = ready_at;
            }
        }
        changed |= self.source_loading != loading;
        self.source_loading = loading;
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
                            summary
                                .text
                                .push_str(&format!(", {} binary {label}", counts.unknown_files));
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
                        let path = match file.original_path() {
                            Some(original) => format!("{original} → {}", file.path()),
                            None => file.path().to_owned(),
                        };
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
                            prefix: file.status_prefix(false),
                            cells,
                            style: file.style().into(),
                            ..DisplayRow::default()
                        });
                    }
                    Some((summary_rows, Some(list), totals))
                }
                Ok(Some(_)) => bail!("commit summary query returned another kind of result"),
                Ok(None) => None,
                Err(error) => {
                    let summary = vec![DisplayRow {
                        text: format!("{error:#}"),
                        style: "error".into(),
                        ..DisplayRow::default()
                    }];
                    Some((summary, None, ChangeTotals::Unavailable))
                }
            };
            if let Some((summary, files, totals)) = summary {
                let info = commit
                    .map(|commit| {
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
                            DisplayRow::default(),
                        ];
                        rows.extend(commit.message.lines().map(|line| DisplayRow {
                            text: line.to_owned(),
                            ..DisplayRow::default()
                        }));
                        rows
                    })
                    .unwrap_or_default();
                self.published = Some(HistorySummary {
                    commit: query.clone(),
                    info,
                    summary,
                    files,
                    totals,
                });
                self.state = QueryState::Idle {
                    query: Some(query.clone()),
                };
                changed = true;
            }
        }
        if changed
            || self.column_alignment != self.published_alignment
            || matches!(
                event,
                Event::Init | Event::ViewEntered | Event::ViewCloned | Event::Preview
            )
        {
            self.published_alignment = self.column_alignment;
            let loading = !matches!(self.state, QueryState::Idle { .. });
            if event == Event::Preview && loading {
                self.focus_on_ready = true;
            }
            let focus_on_ready = !loading && std::mem::take(&mut self.focus_on_ready);
            let path = self
                .published
                .as_ref()
                .map(|summary| summary.commit.clone())
                .unwrap_or_default();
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
                                .map(|summary| summary.info.clone())
                                .unwrap_or_default(),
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
                                .map(|summary| summary.summary.clone())
                                .unwrap_or_default(),
                            column_alignment: self.column_alignment,
                        },
                    },
                ],
                layout: PreviewLayout::Rows,
                focus: event == Event::Preview || focus_on_ready,
            });
        }
        let after_ms = match &self.state {
            QueryState::Waiting { ready_at, .. } => {
                Some(ready_at.saturating_duration_since(now).as_millis() as u64)
            }
            QueryState::Running { .. } => Some(50),
            QueryState::Idle { .. } => None,
        };
        if let Some(after_ms) = after_ms {
            output.requests.push(HostRequest::Schedule { after_ms });
        }
        Ok(())
    }
}
