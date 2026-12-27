mod navigation;
mod projection;
#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, ops::Range, time::Instant};

use anyhow::{Result, ensure};
use zess_protocol::{
    ProjectDocumentEdit, ProjectTransaction, ProjectTransactionId,
    workspace_view::{DocumentPane, LayerContent, ProjectDocumentPosition, ProjectEditsPosition},
};
use zess_text::{Selection, TextBuffer, TrackedSelection};

use crate::{documents::Documents, multi_buffer::SectionPosition, statusline::LOADING_DELAY};

pub(super) use navigation::ProjectEditsJump;
use projection::Viewport;

pub(super) struct ProjectEdits {
    id: ProjectTransactionId,
    inline_edits: BTreeSet<ProjectTransactionId>,
    title: String,
    files: Vec<File>,
    active: usize,
    top: SectionPosition,
    viewport_size: Option<(usize, usize)>,
    reveal_cursor: bool,
    viewport: Viewport,
}

impl ProjectEdits {
    pub(super) fn new(
        view_id: u64,
        transaction: ProjectTransaction,
        position: ProjectEditsPosition,
    ) -> Result<Self> {
        let count = transaction.documents.len();
        ensure!(count > 0, "the transaction did not edit any documents");
        ensure!(
            position.active_file < count && position.top_file < count,
            "invalid project edits position"
        );
        let reveal_cursor = position.documents.is_empty();
        let mut positions = position.documents.into_iter();
        let files = transaction
            .documents
            .into_iter()
            .map(|edit| File::new(view_id, edit, positions.next().flatten()))
            .collect::<Result<_>>()?;
        Ok(Self {
            id: transaction.id,
            inline_edits: position.inline_edits,
            title: transaction.title,
            files,
            active: position.active_file,
            top: SectionPosition {
                file: position.top_file,
                row: position.top_row,
            },
            viewport_size: position.viewport_size,
            reveal_cursor,
            viewport: Viewport::default(),
        })
    }

    pub(super) const fn id(&self) -> ProjectTransactionId {
        self.id
    }

    pub(super) fn accept_inline_edit(&mut self, id: ProjectTransactionId) {
        self.inline_edits.insert(id);
    }

    pub(super) fn owns_transaction(&self, id: ProjectTransactionId) -> bool {
        self.id == id || self.inline_edits.contains(&id)
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn active_document(&self) -> DocumentPane {
        self.files[self.active].pane
    }

    pub(super) fn ready(&self) -> bool {
        matches!(self.files[self.active].source, Source::Loaded(_))
    }

    pub(super) fn sync(&mut self, documents: &mut Documents) -> Result<()> {
        for file in &mut self.files {
            file.sync(documents)?;
            if !matches!(file.source, Source::Loaded(_))
                && let Some(text) = documents.text_for_view(file.pane)
            {
                text.set_editable_excerpts(file.pane.view_id, &[]);
            }
        }
        Ok(())
    }

    pub(super) fn content(&self, documents: &Documents) -> LayerContent {
        let (edits, positions) = self
            .files
            .iter()
            .map(|file| file.snapshot(documents))
            .unzip();
        LayerContent::ProjectEdits {
            transaction: ProjectTransaction {
                id: self.id,
                title: self.title.clone(),
                documents: edits,
            },
            position: ProjectEditsPosition {
                active_file: self.active,
                inline_edits: self.inline_edits.clone(),
                top_file: self.top.file,
                top_row: self.top.row,
                viewport_size: self.viewport_size,
                documents: positions,
            },
        }
    }

    pub(super) fn duplicate(&self, view_id: u64, documents: &mut Documents) -> Self {
        let files = self
            .files
            .iter()
            .map(|file| {
                let pane = DocumentPane {
                    view_id,
                    ..file.pane
                };
                if let Some(text) = documents.text_for_view(pane) {
                    if matches!(file.source, Source::Loaded(_)) {
                        text.clone_view(file.pane.view_id, view_id);
                    } else {
                        text.set_editable_excerpts(view_id, &[]);
                    }
                }
                File {
                    pane,
                    version: file.version,
                    modified_before_edit: file.modified_before_edit,
                    source: file.source.clone(),
                }
            })
            .collect();
        Self {
            id: self.id,
            inline_edits: self.inline_edits.clone(),
            title: self.title.clone(),
            files,
            active: self.active,
            top: self.top,
            viewport_size: self.viewport_size,
            reveal_cursor: self.reveal_cursor,
            viewport: Viewport::default(),
        }
    }

    pub(super) fn update(&mut self, transaction: ProjectTransaction) -> Result<()> {
        ensure!(
            self.id == transaction.id
                && self
                    .files
                    .iter()
                    .map(|file| file.pane.buffer_id)
                    .eq(transaction.documents.iter().map(|edit| edit.buffer_id)),
            "history changed the transaction's document membership"
        );
        *self = Self::new(
            self.active_document().view_id,
            transaction,
            ProjectEditsPosition {
                active_file: self.active,
                inline_edits: self.inline_edits.clone(),
                top_file: self.top.file,
                top_row: self.top.row,
                ..Default::default()
            },
        )?;
        Ok(())
    }

    pub(super) const fn reveal(&mut self) {
        self.reveal_cursor = true;
    }

    fn edit_range(&self, documents: &Documents) -> Option<Range<usize>> {
        let file = &self.files[self.active];
        let text = documents.text(file.pane.buffer_id)?;
        let line = documents
            .position(file.pane.buffer_id, file.pane.view_id)?
            .0;
        let lines = file
            .excerpts(text)
            .into_iter()
            .find(|lines| lines.contains(&line))?;
        let start = text.line_to_char(lines.start);
        // Removing the last newline would join the excerpt with a hidden line.
        let end = if lines.end == text.line_count() {
            text.rope().len_chars()
        } else {
            text.previous_grapheme_boundary(text.line_to_char(lines.end))
        };
        Some(start..end)
    }

    pub(super) fn contains(&self, documents: &Documents, transaction: &ProjectTransaction) -> bool {
        let [edit] = transaction.documents.as_slice() else {
            return false;
        };
        self.active_document().buffer_id == edit.buffer_id
            && documents.synchronized_version(edit.buffer_id) == Some(edit.version)
            && self.edit_range(documents).is_some_and(|visible| {
                edit.ranges
                    .iter()
                    .all(|range| range.start >= visible.start && range.end <= visible.end)
            })
    }
}

struct File {
    pane: DocumentPane,
    version: u64,
    modified_before_edit: bool,
    source: Source,
}

impl File {
    fn new(
        view_id: u64,
        mut edit: ProjectDocumentEdit,
        position: Option<ProjectDocumentPosition>,
    ) -> Result<Self> {
        ensure!(
            !edit.ranges.is_empty(),
            "no edit ranges for document {}",
            edit.buffer_id
        );
        edit.ranges.sort_by_key(|range| (range.start, range.end));
        Ok(Self {
            pane: DocumentPane {
                view_id,
                buffer_id: edit.buffer_id,
            },
            version: edit.version,
            modified_before_edit: edit.modified_before_edit,
            source: Source::Waiting {
                ranges: edit.ranges,
                position,
                deadline: Instant::now() + LOADING_DELAY,
            },
        })
    }

    fn sync(&mut self, documents: &mut Documents) -> Result<()> {
        let DocumentPane { buffer_id, view_id } = self.pane;
        let Some(version) = documents.synchronized_version(buffer_id) else {
            return Ok(());
        };
        if matches!(self.source, Source::Loaded(_)) {
            self.version = version;
            return Ok(());
        }
        let Source::Waiting {
            ranges, position, ..
        } = &self.source
        else {
            return Ok(());
        };
        if version < self.version {
            return Ok(());
        }
        if version > self.version {
            self.source = Source::Outdated(ranges.clone());
            return Ok(());
        }
        let text = documents
            .text_for_view(self.pane)
            .expect("a synchronized document has a replica");
        ensure!(
            ranges
                .iter()
                .all(|range| range.start <= range.end && range.end <= text.rope().len_chars()),
            "invalid edit range for document {buffer_id}"
        );
        if let Some(position) = position {
            ensure!(
                !position.excerpts.is_empty()
                    && position
                        .excerpts
                        .iter()
                        .all(|lines| !lines.is_empty() && lines.end <= text.line_count())
                    && position
                        .excerpts
                        .windows(2)
                        .all(|pair| pair[0].end <= pair[1].start),
                "invalid excerpt lines for document {buffer_id}"
            );
            text.restore_workspace_view(view_id, &position.view)?;
            text.set_editable_excerpts(view_id, &position.excerpts);
        } else {
            let excerpts = initial_excerpts(text, ranges);
            text.set_editable_excerpts(view_id, &excerpts);
            text.select_at(view_id, ranges[0].start, false);
        }
        // One selection per edit keeps adjacent and overlapping jumps independent.
        let anchors = ranges
            .iter()
            .map(|range| text.track_selection(Selection::single(range.start, range.end)))
            .collect();
        self.source = Source::Loaded(anchors);
        Ok(())
    }

    fn snapshot(
        &self,
        documents: &Documents,
    ) -> (ProjectDocumentEdit, Option<ProjectDocumentPosition>) {
        let DocumentPane { buffer_id, view_id } = self.pane;
        let (version, ranges, position) = match &self.source {
            Source::Waiting {
                ranges, position, ..
            } => (self.version, ranges.clone(), position.clone()),
            Source::Outdated(ranges) => (self.version, ranges.clone(), None),
            Source::Loaded(_) => (
                documents
                    .synchronized_version(buffer_id)
                    .unwrap_or(self.version),
                self.ranges().collect(),
                documents
                    .text(buffer_id)
                    .map(|text| ProjectDocumentPosition {
                        view: text.view(view_id).workspace_state(),
                        excerpts: self.excerpts(text),
                    }),
            ),
        };
        (
            ProjectDocumentEdit {
                buffer_id,
                version,
                modified_before_edit: self.modified_before_edit,
                ranges,
            },
            position,
        )
    }

    fn ranges(&self) -> impl DoubleEndedIterator<Item = Range<usize>> {
        let anchors = match &self.source {
            Source::Loaded(anchors) => anchors.as_slice(),
            _ => &[],
        };
        anchors.iter().map(|anchor| {
            let selection = anchor.selection();
            let range = selection.primary();
            range.from()..range.to()
        })
    }

    fn excerpts(&self, text: &TextBuffer) -> Vec<Range<usize>> {
        text.editable_excerpt_lines(self.pane.view_id)
            .unwrap_or_default()
    }
}

fn initial_excerpts(text: &TextBuffer, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
    const CONTEXT: usize = 2;
    let mut excerpts: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        let lines = changed_lines(text, range);
        let first = lines.start.saturating_sub(CONTEXT);
        let end = (lines.end + CONTEXT).min(text.line_count());
        if let Some(previous) = excerpts.last_mut()
            && first <= previous.end
        {
            previous.end = previous.end.max(end);
        } else {
            excerpts.push(first..end);
        }
    }
    excerpts
}

#[derive(Clone)]
enum Source {
    Waiting {
        ranges: Vec<Range<usize>>,
        position: Option<ProjectDocumentPosition>,
        deadline: Instant,
    },
    Loaded(Vec<TrackedSelection>),
    Outdated(Vec<Range<usize>>),
}

fn changed_lines(text: &TextBuffer, range: &Range<usize>) -> Range<usize> {
    let last = range.end.saturating_sub(1).max(range.start);
    text.rope().char_to_line(range.start)..text.rope().char_to_line(last) + 1
}
