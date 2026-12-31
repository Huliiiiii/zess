use anyhow::{Context, Result};
use zess_filter::{Case, Filter};
use zess_plugin::{
    BufferPlugin, HostRequest, ItemSelectionSource, ItemSourceRevision, PluginInput, PluginOutput,
    PreviewContent,
    review::{IndexRepresentation, ReviewSource, ThreadId},
};
use zess_ui::{ColumnAlignment, Display, DisplayRow};

use super::{Author, Review, Thread, thread_id};
use crate::builtin::Event;

impl BufferPlugin for Review {
    fn rebuilds_page_projection(&self) -> bool {
        true
    }

    fn update(
        &mut self,
        input: &PluginInput,
        _: &mut dyn zess_plugin::PluginHost,
    ) -> Result<PluginOutput> {
        let event = Event::parse(&input.event);
        if event == Event::ViewLeaving {
            return Ok(PluginOutput::default());
        }
        let filter = input
            .query
            .as_ref()
            .map(|query| Filter::compile(query, Case::Sensitive))
            .transpose()?
            .unwrap_or_default();
        if event == Event::Open {
            let id = input
                .selection
                .primary
                .as_deref()
                .context("select a discussion first")?
                .parse()?;
            // Only acknowledge messages present when the client issued the command.
            if let ItemSelectionSource::PageCommand(Some(revision)) = input.item_selection_source {
                self.read(id, revision.0)?;
            }
        }

        let rows = self
            .threads
            .iter()
            .enumerate()
            .map(|(index, thread)| thread.row(thread_id(index)))
            .filter(|row| filter.is_match(&row.text))
            .collect::<Vec<_>>();
        let mut selection = input.view_selection().clone();
        selection.reconcile(&rows);
        let preview_rows = match &selection.primary {
            Some(id) => self.thread(id.parse()?)?.preview(),
            None => Vec::new(),
        };
        let preview = HostRequest::Preview {
            path: selection.primary.clone().unwrap_or_default(),
            content: PreviewContent::Rows {
                rows: preview_rows,
                column_alignment: ColumnAlignment::None,
            },
            focus: event == Event::Preview && selection.primary.is_some(),
        };

        let header = if self.threads.is_empty() {
            "No discussions yet".into()
        } else if rows.is_empty() {
            "No matching discussions".into()
        } else {
            format!(
                "Discussions · {} total · {} unread",
                self.threads.len(),
                self.unread_count()
            )
        };
        Ok(PluginOutput {
            display: Some(Display {
                title: "Review inbox".into(),
                header,
                rows,
                ..Display::default()
            }),
            item_source_revision: Some(ItemSourceRevision(self.revision)),
            selection: Some(selection),
            requests: vec![preview],
            ..PluginOutput::default()
        })
    }
}

impl Thread {
    fn row(&self, id: ThreadId) -> DisplayRow {
        let quote = &self.quote;
        let marker = if self.unread() { "●" } else { " " };
        let summary = self.messages[0]
            .body
            .trim()
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect::<String>();
        DisplayRow {
            id: id.to_string(),
            text: format!(
                "{marker} {id}  {}:{}  {}",
                quote.source.path().display(),
                quote.start_line,
                visible_line(&summary)
            ),
            ..DisplayRow::default()
        }
    }

    fn preview(&self) -> Vec<DisplayRow> {
        let quote = &self.quote;
        let source = match &quote.source {
            ReviewSource::Document { .. } => "Document",
            ReviewSource::Worktree { .. } => "Worktree",
            ReviewSource::Index { representation, .. } => match representation {
                IndexRepresentation::Blob => "Index",
                IndexRepresentation::Worktree => "Index (worktree filters)",
            },
            ReviewSource::Head { .. } => "HEAD",
            ReviewSource::Commit { commit, .. } => commit.as_str(),
        };
        let mut rows = vec![DisplayRow {
            text: format!(
                "{source}  {}:{}–{}",
                quote.source.path().display(),
                quote.start_line,
                quote.end_line
            ),
            style: "constant".into(),
            ..DisplayRow::default()
        }];
        let width = quote.end_line.to_string().len();
        rows.extend(quote.code.lines().enumerate().map(|(offset, line)| {
            let number = quote.start_line + offset;
            DisplayRow {
                text: format!("{number:>width$} │ {}", visible_line(line)),
                ..DisplayRow::default()
            }
        }));
        for message in &self.messages {
            rows.push(DisplayRow::default());
            let author = match &message.author {
                Author::User => "You".to_owned(),
                Author::Agent { model, role } => {
                    format!("Agent · {model} · {role} (self-reported)")
                }
            };
            rows.push(DisplayRow {
                text: author,
                style: "constant".into(),
                ..DisplayRow::default()
            });
            rows.extend(message.body.lines().map(|line| DisplayRow {
                text: visible_line(line),
                ..DisplayRow::default()
            }));
        }
        rows
    }
}

fn visible_line(line: &str) -> String {
    line.replace('\t', "    ").replace(char::is_control, "�")
}
