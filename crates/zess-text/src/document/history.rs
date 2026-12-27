use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

use anyhow::{Result, ensure};
use helix_core::{
    Range, Rope, Selection, Transaction,
    history::{History, State},
};
use zess_protocol::{
    ProjectHistoryDirection, ProjectTransactionId,
    document::{DocumentHistory, HistoryRevision},
};

use super::{
    EditGroup, EditOwner, EditTransaction, TextBuffer, replacements, selection_from_state,
    selection_state, transaction,
};

/// A committed edge on the active Helix branch. The marker expires on a
/// fork before this edge or a history replacement, even if indices are reused.
pub struct ProjectRevision {
    before: usize,
    after: usize,
    marker: Weak<ProjectTransactionId>,
}

impl ProjectRevision {
    pub fn is_active(&self) -> bool {
        self.marker.strong_count() != 0
    }
}

fn changed_ranges(transaction: &Transaction) -> Selection {
    let mut old_end = 0;
    let mut new_end = 0;
    transaction
        .changes_iter()
        .map(|(start, end, insert)| {
            let from = new_end + (start - old_end);
            old_end = end;
            new_end = from + insert.map_or(0, |value| value.chars().count());
            Range::new(from, new_end)
        })
        .collect()
}

impl TextBuffer {
    pub(crate) fn commit_revision(&mut self, transaction: &Transaction, original: &State) {
        // Helix appends revisions, so all higher indices on this branch are
        // descendants that the new commit removes from the redo path.
        let current = self.history_revision();
        while self
            .project_revisions
            .last_key_value()
            .is_some_and(|(&revision, _)| revision > current)
        {
            self.project_revisions.pop_last();
        }
        self.history.commit_revision(transaction, original);
    }

    pub fn next_project_transaction(
        &mut self,
        direction: ProjectHistoryDirection,
    ) -> Option<ProjectTransactionId> {
        if self.has_pending_history() || self.project_revisions.is_empty() {
            return None;
        }
        let revision = match direction {
            ProjectHistoryDirection::Undo => self.history_revision(),
            ProjectHistoryDirection::Redo => {
                self.history.redo()?;
                let next = self.history_revision();
                self.history.undo();
                next
            }
        };
        self.project_revisions.get(&revision).map(|id| **id)
    }

    /// Commits a nonempty workspace edit after any open typing group.
    pub fn commit_project_transaction(
        &mut self,
        id: ProjectTransactionId,
        transaction: Transaction,
    ) -> (ProjectRevision, Selection) {
        let ranges = changed_ranges(&transaction);
        let before = self
            .commit_document_transaction(transaction)
            .expect("prepared project edits contain at least one change");
        let after = self.history_revision();
        let marker = Arc::new(id);
        let revision = ProjectRevision {
            before,
            after,
            marker: Arc::downgrade(&marker),
        };
        self.project_revisions.insert(after, marker);
        (revision, ranges)
    }

    pub fn validate_project_history(
        &self,
        revisions: &[ProjectRevision],
        direction: ProjectHistoryDirection,
    ) -> Result<()> {
        ensure!(!self.readonly, "buffer is read-only");
        ensure!(
            !self.has_pending_history(),
            "document has an unfinished edit"
        );
        let first = revisions
            .first()
            .expect("an edited document has a committed revision");
        let last = revisions.last().unwrap();
        ensure!(
            revisions.iter().all(|revision| self
                .project_revisions
                .get(&revision.after)
                .is_some_and(|marker| std::ptr::eq(Arc::as_ptr(marker), revision.marker.as_ptr()))),
            "project edits no longer belong to the active history"
        );
        ensure!(
            revisions
                .windows(2)
                .all(|pair| pair[0].after == pair[1].before),
            "document has other edits between project revisions"
        );
        let expected = match direction {
            ProjectHistoryDirection::Undo => last.after,
            ProjectHistoryDirection::Redo => first.before,
        };
        ensure!(
            self.history_revision() == expected,
            "document has other edits at the history boundary"
        );
        Ok(())
    }

    /// Moves across the exact revisions validated for this document.
    pub fn apply_project_history(
        &mut self,
        revisions: &[ProjectRevision],
        direction: ProjectHistoryDirection,
    ) -> Selection {
        self.validate_project_history(revisions, direction)
            .expect("all project documents must pass validation before applying history");
        let mut ranges: Option<Selection> = None;
        for _ in revisions {
            let transaction = self
                .move_history(direction)
                .expect("each active project revision has a matching history step");
            let changed = changed_ranges(&transaction);
            ranges = Some(if let Some(previous) = ranges {
                previous
                    .map(transaction.changes())
                    .into_iter()
                    .chain(changed)
                    .collect()
            } else {
                changed
            });
        }
        ranges.expect("a project edit contains at least one revision")
    }

    pub fn history_revision(&self) -> usize {
        self.history.current_revision()
    }

    /// Marks the revision sent for saving, which can precede later local edits.
    pub const fn mark_history_saved(&mut self, revision: usize) {
        if self.saved_revision != revision {
            self.saved_revision = revision;
            self.document_version += 1;
        }
    }

    /// The branch reachable with undo and redo, plus the uncommitted insert group.
    pub fn replica_history(&mut self, client: Option<u64>) -> DocumentHistory {
        let pending = match &self.group {
            EditTransaction::Active(group) if !group.transaction.changes().is_empty() => {
                let after = group
                    .owner
                    .local()
                    .and_then(|id| self.views.get(&id))
                    .map_or_else(
                        || {
                            group
                                .original
                                .selection
                                .clone()
                                .map(group.transaction.changes())
                        },
                        |view| view.selection.clone(),
                    );
                Some(HistoryRevision {
                    project: None,
                    changes: replacements(&group.transaction),
                    before: selection_state(&group.original.selection),
                    after: selection_state(&after),
                })
            }
            _ => None,
        };
        let mut root = match &self.group {
            EditTransaction::Idle => self.rope.clone(),
            EditTransaction::Active(group) => group.original.doc.clone(),
        };
        let original = self.history.current_revision();
        let mut current = 0;
        while let Some(inverse) = self.history.undo() {
            inverse.apply(&mut root);
            current += 1;
        }

        let mut revisions = Vec::new();
        let mut saved = (self.saved_revision == 0).then_some(0);
        while let Some(forward) = self.history.redo() {
            let changes = replacements(forward);
            let after = selection_state(forward.selection().expect("committed revision selection"));
            let revision = self.history.current_revision();
            let inverse = self.history.undo().unwrap();
            let before = selection_state(inverse.selection().expect("undo selection"));
            self.history.redo();
            revisions.push(HistoryRevision {
                project: self.project_revisions.get(&revision).map(|id| **id),
                changes,
                before,
                after,
            });
            if revision == self.saved_revision {
                saved = Some(revisions.len());
            }
        }
        while self.history.current_revision() != original {
            self.history
                .undo()
                .expect("original revision is on the active undo branch");
        }
        DocumentHistory {
            root: (!revisions.is_empty() || pending.is_some()).then(|| root.to_string()),
            revisions,
            current,
            saved,
            pending_view: match &self.group {
                EditTransaction::Active(group) if pending.is_some() => {
                    group.owner.view_for_client(client)
                }
                _ => None,
            },
            pending,
        }
    }

    pub fn restore_history(&mut self, state: &DocumentHistory) -> Result<()> {
        ensure!(
            state.current <= state.revisions.len(),
            "invalid current undo revision"
        );
        let mut rope = state
            .root
            .as_deref()
            .map_or_else(|| self.rope.clone(), Rope::from_str);
        let mut history = History::default();
        let mut projects = BTreeMap::new();
        for revision in &state.revisions {
            let forward = transaction(&rope, &revision.changes)?;
            let before = State {
                doc: rope.clone(),
                selection: selection_from_state(&revision.before, rope.len_chars())?,
            };
            ensure!(forward.apply(&mut rope), "undo revision does not apply");
            let after = selection_from_state(&revision.after, rope.len_chars())?;
            history.commit_revision(&forward.with_selection(after), &before);
            if let Some(id) = revision.project {
                projects.insert(history.current_revision(), Arc::new(id));
            }
        }
        while history.current_revision() > state.current {
            history.undo().unwrap().apply(&mut rope);
        }
        let group = if let Some(revision) = &state.pending {
            let change = transaction(&rope, &revision.changes)?;
            let original = State {
                doc: rope.clone(),
                selection: selection_from_state(&revision.before, rope.len_chars())?,
            };
            ensure!(change.apply(&mut rope), "open undo group does not apply");
            EditTransaction::Active(EditGroup {
                original,
                transaction: change,
                owner: EditOwner::Replica {
                    client: None,
                    view: state.pending_view,
                },
            })
        } else {
            EditTransaction::Idle
        };
        ensure!(
            rope == self.rope,
            "undo history does not match the document contents"
        );
        self.history = history;
        self.project_revisions = projects;
        self.group = group;
        self.saved_revision = state.saved.unwrap_or(usize::MAX);
        Ok(())
    }
}
