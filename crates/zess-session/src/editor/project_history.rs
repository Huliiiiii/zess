use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail};
use helix_core::{Selection, Transaction};
use zess_error::ErrorReport;
use zess_plugin::BufferId;
use zess_protocol::{
    CommandOutcome, ProjectDocumentEdit, ProjectHistoryDirection, ProjectTransaction,
    ProjectTransactionId,
};
use zess_text::{ProjectRevision, TextBuffer, TrackedSelection};

use super::{Buffer, Session};

pub(super) type ProjectHistory = BTreeMap<ProjectTransactionId, HistoryEntry>;

struct DocumentHistoryEntry {
    modified_before_edit: bool,
    revisions: Vec<ProjectRevision>,
}

impl DocumentHistoryEntry {
    fn is_active(&self) -> bool {
        self.revisions.iter().all(ProjectRevision::is_active)
    }

    fn edit(
        &self,
        buffer_id: BufferId,
        text: &TextBuffer,
        ranges: Selection,
    ) -> ProjectDocumentEdit {
        ProjectDocumentEdit {
            buffer_id,
            version: text.document_version(),
            modified_before_edit: self.modified_before_edit,
            ranges: ranges.into_iter().map(|r| r.from()..r.to()).collect(),
        }
    }
}

pub(super) struct HistoryEntry {
    title: String,
    documents: BTreeMap<BufferId, DocumentHistoryEntry>,
}

impl HistoryEntry {
    fn is_active(&self) -> bool {
        self.documents.values().all(DocumentHistoryEntry::is_active)
    }

    fn validate(
        &self,
        buffers: &BTreeMap<BufferId, Buffer>,
        direction: ProjectHistoryDirection,
    ) -> Result<()> {
        for (id, document) in &self.documents {
            let Some(Buffer::Text(text)) = buffers.get(id) else {
                bail!("project edit buffer {id} is no longer open");
            };
            text.validate_project_history(&document.revisions, direction)
                .with_context(|| format!("cannot change project history in buffer {id}"))?;
        }
        Ok(())
    }
}

pub(super) struct PendingTransaction {
    id: ProjectTransactionId,
    entry: HistoryEntry,
    ranges: BTreeMap<BufferId, TrackedSelection>,
}

impl PendingTransaction {
    pub(super) fn new(title: String) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: ProjectTransactionId(NEXT.fetch_add(1, Ordering::Relaxed)),
            entry: HistoryEntry {
                title,
                documents: BTreeMap::new(),
            },
            ranges: BTreeMap::new(),
        }
    }

    pub(super) fn edited_buffers(&self) -> impl Iterator<Item = BufferId> {
        self.entry.documents.keys().copied()
    }

    pub(super) fn validate_continuation(&self, session: &Session) -> Result<()> {
        self.entry
            .validate(&session.buffers, ProjectHistoryDirection::Undo)
    }

    pub(super) fn commit(
        &mut self,
        buffer: BufferId,
        text: &mut TextBuffer,
        transaction: Transaction,
    ) {
        let document = self
            .entry
            .documents
            .entry(buffer)
            .or_insert_with(|| DocumentHistoryEntry {
                modified_before_edit: text.modified(),
                revisions: Vec::new(),
            });
        let (revision, changed) = text.commit_project_transaction(self.id, transaction);
        document.revisions.push(revision);

        // Earlier batches have already followed this edit through the buffer.
        let ranges = if let Some(previous) = self.ranges.remove(&buffer) {
            previous.selection().into_iter().chain(changed).collect()
        } else {
            changed
        };
        self.ranges.insert(buffer, text.track_selection(ranges));
    }
}

impl Session {
    pub(super) fn finish_project_transaction(
        &mut self,
        tx: PendingTransaction,
        result: Result<()>,
    ) -> CommandOutcome {
        let error = result.err().map(|error| ErrorReport::capture(&error));
        let PendingTransaction { id, entry, ranges } = tx;
        if ranges.is_empty() {
            return match error {
                Some(error) => CommandOutcome::Failed { error },
                None => CommandOutcome::Applied,
            };
        }

        let documents = ranges
            .into_iter()
            .filter_map(|(buffer, selection)| {
                let text = self.document(buffer)?;
                let document = &entry.documents[&buffer];
                document
                    .is_active()
                    .then(|| document.edit(buffer, text, selection.selection()))
            })
            .collect();
        let transaction = ProjectTransaction {
            id,
            title: entry.title.clone(),
            documents,
        };
        self.project_history.insert(id, entry);
        self.project_history.retain(|_, entry| entry.is_active());
        CommandOutcome::ProjectEdited { transaction, error }
    }

    pub(super) fn apply_project_history(
        &mut self,
        id: ProjectTransactionId,
        direction: ProjectHistoryDirection,
    ) -> Result<CommandOutcome> {
        self.project_history.retain(|_, entry| entry.is_active());
        let entry = self
            .project_history
            .get(&id)
            .context("project edit is no longer in the active history")?;
        entry.validate(&self.buffers, direction)?;

        let documents = entry
            .documents
            .iter()
            .map(|(&buffer, document)| {
                let Some(Buffer::Text(text)) = self.buffers.get_mut(&buffer) else {
                    unreachable!("all project documents were validated before moving history")
                };
                let ranges = text.apply_project_history(&document.revisions, direction);
                document.edit(buffer, text, ranges)
            })
            .collect();
        let transaction = ProjectTransaction {
            id,
            title: entry.title.clone(),
            documents,
        };
        Ok(CommandOutcome::ProjectHistoryChanged {
            transaction,
            direction,
        })
    }
}
