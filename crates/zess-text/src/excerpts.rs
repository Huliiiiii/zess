use std::ops;

use anyhow::{Context, Result, ensure};
use helix_core::{
    Assoc, ChangeSet, RopeSlice, Selection, Transaction, graphemes::prev_grapheme_boundary,
    line_ending::line_end_char_index,
};
use zess_protocol::{ProjectHistoryDirection, ProjectTransactionId};

use super::{EditTransaction, TextBuffer, TextMode, TextView};

#[derive(Clone)]
pub(super) struct EditableExcerpts(Vec<ops::Range<usize>>);

impl EditableExcerpts {
    pub(super) fn ranges(&self) -> &[ops::Range<usize>] {
        &self.0
    }

    fn contains(&self, from: usize, to: usize) -> bool {
        let index = self.0.partition_point(|excerpt| excerpt.end < from);
        self.0
            .get(index)
            .is_some_and(|excerpt| excerpt.start <= from && to <= excerpt.end)
    }

    fn contains_selection(&self, slice: RopeSlice<'_>, selection: &Selection) -> bool {
        selection.iter().all(|range| {
            // A normal-mode cursor may cover the line ending. Allow insertion
            // before it, but check the exact changed range before deleting it.
            let last = if range.is_empty() {
                range.to()
            } else {
                prev_grapheme_boundary(slice, range.to())
            };
            self.contains(range.from(), last)
        })
    }

    pub(super) fn check_selection(
        &self,
        slice: RopeSlice<'_>,
        selection: &Selection,
    ) -> Result<()> {
        ensure!(
            self.contains_selection(slice, selection),
            "Selection extends outside a visible excerpt. Open the full file to select this range."
        );
        Ok(())
    }

    pub(super) fn check_transaction(&self, transaction: &Transaction) -> Result<()> {
        for (from, to, _) in transaction.changes_iter() {
            ensure!(
                self.contains(from, to),
                "Edit extends outside a visible excerpt. Open the full file to edit this range."
            );
        }
        Ok(())
    }

    pub(super) fn map(&mut self, changes: &ChangeSet) {
        changes.update_positions(self.0.iter_mut().flat_map(|range| {
            [
                (&mut range.start, Assoc::Before),
                (&mut range.end, Assoc::After),
            ]
        }));
    }
}

impl TextView {
    pub(super) fn selection_is_visible(&self, slice: RopeSlice<'_>, selection: &Selection) -> bool {
        self.editable_excerpts.as_ref().is_none_or(|excerpts| {
            excerpts.contains_selection(slice, selection)
                && (self.mode != TextMode::Insert
                    || selection
                        .iter()
                        .all(|range| excerpts.contains(range.head, range.head)))
        })
    }

    pub(super) fn check_visible_selection(&self, slice: RopeSlice<'_>) -> Result<()> {
        ensure!(
            self.selection_is_visible(slice, &self.selection),
            "Selection extends outside a visible excerpt. Open the full file to select this range."
        );
        Ok(())
    }

    // Restored positions and history selections can originate in another view.
    pub(super) fn constrain_selection(&mut self, slice: RopeSlice<'_>) {
        let Some(excerpts) = &self.editable_excerpts else {
            return;
        };
        if excerpts.0.is_empty() || self.selection_is_visible(slice, &self.selection) {
            return;
        }
        let cursor = self.cursor_char(slice);
        let position = excerpts
            .0
            .iter()
            .map(|range| cursor.clamp(range.start, range.end))
            .min_by_key(|&position| cursor.abs_diff(position))
            .unwrap();
        self.selection = if self.mode == TextMode::Insert {
            Selection::point(position)
        } else {
            Selection::point(position).ensure_invariants(slice)
        };
    }
}

impl TextBuffer {
    pub(super) fn with_visible_selection<T>(
        &mut self,
        id: u64,
        command: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let view = &self.views[&id];
        if view.editable_excerpts.is_none() {
            return command(self);
        }
        let previous = view.selection.clone();
        let previous_scroll = view.scroll_intent;
        let version = self.version;
        let result = command(self);
        if version == self.version {
            let view = self.views.get_mut(&id).unwrap();
            if let Err(error) = view.check_visible_selection(self.rope.slice(..)) {
                view.selection = previous;
                view.scroll_intent = previous_scroll;
                return Err(error);
            }
        }
        result
    }

    /// Limits edits in this view to sorted, disjoint, zero-based line ranges.
    /// An empty list blocks all edits until the excerpts are ready.
    pub fn set_editable_excerpts(&mut self, view_id: u64, lines: &[ops::Range<usize>]) {
        self.ensure_view(view_id);
        let slice = self.rope.slice(..);
        let ranges: Vec<_> = lines
            .chunk_by(|left, right| left.end == right.start)
            .map(|run| {
                let end_line = run.last().unwrap().end;
                let end = if end_line == slice.len_lines() {
                    slice.len_chars()
                } else {
                    line_end_char_index(&slice, end_line - 1)
                };
                slice.line_to_char(run[0].start)..end
            })
            .collect();
        let view = self.views.get_mut(&view_id).unwrap();
        if view
            .editable_excerpts
            .as_ref()
            .is_some_and(|old| old.0 == ranges)
        {
            return;
        }
        view.cancel_pending_input(slice);
        view.editable_excerpts = Some(EditableExcerpts(ranges));
        self.refresh_cursors();
    }

    /// Returns the current logical lines after mapping all edits, including
    /// any final empty line that contains an editable end position.
    pub fn editable_excerpt_lines(&self, view_id: u64) -> Option<Vec<ops::Range<usize>>> {
        let excerpts = self.views.get(&view_id)?.editable_excerpts.as_ref()?;
        let mut lines: Vec<ops::Range<usize>> = Vec::new();
        for range in &excerpts.0 {
            let start = self.rope.char_to_line(range.start);
            let end = self.rope.char_to_line(range.end) + 1;
            if let Some(previous) = lines.last_mut()
                && previous.end >= start
            {
                previous.end = previous.end.max(end);
            } else {
                lines.push(start..end);
            }
        }
        Some(lines)
    }

    pub fn clear_editable_excerpts(&mut self, view_id: u64) {
        if let Some(view) = self.views.get_mut(&view_id)
            && view.editable_excerpts.take().is_some()
        {
            view.cancel_pending_input(self.rope.slice(..));
            self.refresh_cursors();
        }
    }

    /// Checks local history steps up to the first project transaction in the
    /// requested count. The caller must verify the returned transaction belongs
    /// to this page before applying any of the local steps.
    pub fn excerpt_history_plan(
        &mut self,
        view_id: u64,
        direction: ProjectHistoryDirection,
        count: usize,
    ) -> Result<(usize, Option<ProjectTransactionId>)> {
        let mut excerpts = self
            .views
            .get(&view_id)
            .context("The document view is no longer available.")?
            .editable_excerpts
            .clone()
            .context("The project excerpts are no longer available.")?;
        ensure!(
            !excerpts.0.is_empty(),
            "The project excerpts are not ready."
        );
        let undo = direction == ProjectHistoryDirection::Undo;
        let mut local = 0;
        if count > 0
            && let EditTransaction::Active(group) = &self.group
            && !group.transaction.changes().is_empty()
        {
            if !undo {
                // Committing the group creates a new branch without a redo step.
                return Ok((0, None));
            }
            let inverse = group.transaction.invert(&group.original.doc);
            excerpts.check_transaction(&inverse)?;
            excerpts.map(inverse.changes());
            local += 1;
        }

        // Helix exposes each transaction by moving the history cursor. Check
        // the whole count and restore the cursor before publishing any steps.
        let original = self.history.current_revision();
        let result = (|| {
            while local < count {
                let next = if undo {
                    self.project_revisions
                        .get(&self.history.current_revision())
                        .map(|id| **id)
                } else {
                    self.next_project_transaction(direction)
                };
                if next.is_some() {
                    return Ok((local, next));
                }
                let Some(transaction) = (if undo {
                    self.history.undo()
                } else {
                    self.history.redo()
                }) else {
                    break;
                };
                excerpts.check_transaction(transaction)?;
                excerpts.map(transaction.changes());
                local += 1;
            }
            Ok((local, None))
        })();
        while self.history.current_revision() != original {
            if undo {
                self.history.redo();
            } else {
                self.history.undo();
            }
        }
        result
    }
}
