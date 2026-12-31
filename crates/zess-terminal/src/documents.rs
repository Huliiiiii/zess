use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};
use zess_git::{
    IndexIdentity, IndexSnapshot, LineChange, StagedLines, compare_lines, stage_changes,
};
use zess_plugin::CommandCount;
use zess_protocol::{
    CommandAction,
    document::{
        DocumentEvent, DocumentHistoryAction, DocumentRequest, DocumentSnapshot, DocumentStream,
    },
    resource::DocumentStage,
    workspace_view::{DocumentPane, DocumentViewState},
};
use zess_text::{
    DocumentStep, InsertHistory, Registers, RenderResult, TextBuffer, TextCommand, TextEffect,
    TextMode,
};

use crate::pages::live_diff::ComparisonLines;

mod inlay_hints;

#[cfg(test)]
mod tests;

pub(crate) struct OptimisticIndex {
    pub(crate) sequence: u64,
    pub(crate) expected: IndexIdentity,
    pub(crate) baseline: Arc<String>,
    pub(crate) head: Option<Arc<String>>,
    pub(crate) text: Arc<String>,
    pub(crate) staged: StagedLines,
    pub(crate) has_unstaged: bool,
    pub(crate) lines: ComparisonLines,
}

struct PredictedChanges {
    baseline: String,
    head: Option<String>,
    text: String,
    staged: StagedLines,
    unstaged: Vec<LineChange>,
}

enum StagePrediction {
    Queued { baseline: String, contents: String },
    Running(mpsc::Receiver<PredictedChanges>),
    Ready(Rc<OptimisticIndex>),
    Unavailable,
}

#[derive(Clone, Copy)]
pub(super) enum CloseTarget {
    Layer(u64),
    Fullscreen(u64),
}

enum Action {
    Step(DocumentStep),
    Save {
        path: Option<String>,
        close: Option<CloseTarget>,
        history_revision: usize,
    },
    Stage {
        path: String,
        request: DocumentStage,
        history_revision: usize,
        version: u64,
        prediction: StagePrediction,
        view_id: u64,
        cursor: Option<(usize, usize)>,
    },
}

enum Dispatch {
    Queued,
    Sent(u64),
    // A replay must use the original base version.
    Replay(u64),
}

struct Pending {
    sequence: u64,
    action: Action,
    dispatch: Dispatch,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each document replica holds one recovery state and can retain the conflicting server snapshot without a separate allocation."
)]
enum Recovery {
    Ready,
    AwaitingSnapshot,
    Conflict(DocumentSnapshot),
}

enum ReloadBase {
    Predecessor(u64),
    Accepted(u64),
}

enum Reload {
    Queued { path: String, base: ReloadBase },
    Submitted,
    AwaitingSnapshot { version: Option<u64> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct LanguageSource {
    pub(super) pane: DocumentPane,
    revision: u64,
    metadata_revision: u64,
}

struct Replica {
    text: TextBuffer,
    inlay_hints: Option<bool>,
    // The workspace language can be unavailable to the local syntax provider.
    workspace_language: Option<String>,
    metadata_revision: u64,
    views: BTreeSet<u64>,
    version: u64,
    modified: bool,
    last_sequence: u64,
    pending: VecDeque<Pending>,
    observed: Option<DocumentSnapshot>,
    recovery: Recovery,
    reload: Option<Reload>,
}

impl Replica {
    fn prepare_write(&mut self) -> usize {
        if !self.text.has_document_steps() {
            self.text.track_changes();
        }
        self.text.finish_document_edit();
        self.queue_recorded_steps();
        self.text.history_revision()
    }

    fn new(snapshot: &DocumentSnapshot, mut text: TextBuffer, last_sequence: u64) -> Result<Self> {
        text.restore_history(&snapshot.history)?;
        Ok(Self {
            text,
            inlay_hints: None,
            workspace_language: None,
            metadata_revision: 0,
            views: BTreeSet::new(),
            version: snapshot.version,
            modified: snapshot.modified,
            last_sequence,
            pending: VecDeque::new(),
            observed: None,
            recovery: Recovery::Ready,
            reload: None,
        })
    }

    fn queue(&mut self, action: Action) {
        self.last_sequence += 1;
        self.pending.push_back(Pending {
            sequence: self.last_sequence,
            action,
            dispatch: Dispatch::Queued,
        });
    }

    fn queue_recorded_steps(&mut self) {
        for step in self.text.take_document_steps() {
            self.queue(Action::Step(step));
        }
    }

    fn is_staging(&self) -> bool {
        self.pending
            .iter()
            .any(|pending| matches!(pending.action, Action::Stage { .. }))
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.text.has_document_steps()
    }

    fn modified(&self) -> bool {
        self.modified
            || self.text.has_document_steps()
            || self.pending.iter().any(|p| {
                matches!(
                    p.action,
                    Action::Step(
                        DocumentStep::Edit { .. }
                            | DocumentStep::History(
                                DocumentHistoryAction::Undo | DocumentHistoryAction::Redo
                            )
                    )
                )
            })
    }

    fn command_ready(&self) -> bool {
        !self.has_pending() && matches!(self.reload, None | Some(Reload::Queued { .. }))
    }

    fn metadata(&mut self, snapshot: &DocumentSnapshot) -> Option<String> {
        let language = snapshot.language.as_deref();
        if self.text.path() != snapshot.path.as_deref().map(Path::new)
            || self.workspace_language != snapshot.language
        {
            self.metadata_revision += 1;
            self.workspace_language.clone_from(&snapshot.language);
        }
        self.text.set_replica_path(snapshot.path.as_deref());
        if self.text.readonly() != snapshot.readonly {
            self.text.set_readonly(snapshot.readonly);
        }
        if self.text.language_id() != language
            && let Err(error) = self.text.set_language(language)
        {
            self.text
                .set_language(None)
                .expect("plain text requires no language resources");
            return Some(error.to_string());
        }
        None
    }

    fn applied_snapshot(&mut self, snapshot: &DocumentSnapshot) -> Result<()> {
        self.text.replace_from_replica(&snapshot.text);
        self.text.restore_history(&snapshot.history)?;
        self.version = snapshot.version;
        self.modified = snapshot.modified;
        Ok(())
    }

    fn observe(&mut self, snapshot: DocumentSnapshot) -> Result<bool> {
        if !matches!(self.recovery, Recovery::Ready) {
            self.recovery = Recovery::Conflict(snapshot);
            return Ok(true);
        }
        if self
            .pending
            .front()
            .is_some_and(|p| !matches!(p.dispatch, Dispatch::Queued))
        {
            // A reconnect snapshot may already include our unacknowledged edit.
            // The replayed receipt distinguishes that from an independent edit.
            self.observed = Some(snapshot);
        } else if !self.has_pending() {
            if snapshot.version == self.version {
                self.modified = snapshot.modified;
            } else {
                self.applied_snapshot(&snapshot)?;
            }
        } else if snapshot.version != self.version {
            self.recovery = Recovery::Conflict(snapshot);
            return Ok(true);
        }
        Ok(false)
    }

    fn receive_snapshot(&mut self, snapshot: DocumentSnapshot) -> Result<Option<String>> {
        let id = snapshot.buffer_id;
        let notice = self.metadata(&snapshot);
        if matches!(self.reload, Some(Reload::AwaitingSnapshot { .. })) {
            self.reload = None;
            self.applied_snapshot(&snapshot)?;
            Ok(notice)
        } else if self.observe(snapshot)? {
            Ok(Some(conflict_notice(id)))
        } else {
            Ok(notice)
        }
    }

    fn sent_action(&self, sequence: u64) -> Option<&Action> {
        let pending = self.pending.front()?;
        (pending.sequence == sequence && matches!(pending.dispatch, Dispatch::Sent(_)))
            .then_some(&pending.action)
    }

    fn reset_dispatch(&mut self) {
        if let Some(pending) = self.pending.front_mut()
            && let Dispatch::Sent(version) = pending.dispatch
        {
            pending.dispatch = Dispatch::Replay(version);
        }
    }

    fn complete(&mut self, version: u64, modified: bool) -> Result<bool> {
        let completed = self.pending.pop_front();
        if let Some(Reload::Queued { base, .. }) = &mut self.reload
            && let ReloadBase::Predecessor(sequence) = *base
            && completed.is_some_and(|pending| pending.sequence == sequence)
        {
            *base = ReloadBase::Accepted(version);
        }
        self.version = version;
        self.modified = modified;
        if let Some(snapshot) = self.observed.take()
            && snapshot.version > version
        {
            return self.observe(snapshot);
        }
        Ok(false)
    }

    fn complete_save(&mut self, version: u64, history_revision: usize) -> Result<bool> {
        self.text.mark_history_saved(history_revision);
        self.complete(version, false)
    }

    fn request(&mut self, buffer_id: u64) -> Option<DocumentRequest> {
        if !matches!(self.recovery, Recovery::Ready) {
            return None;
        }
        if self.pending.is_empty() {
            self.queue_recorded_steps();
        }
        let pending = self.pending.front_mut()?;
        let version = match pending.dispatch {
            Dispatch::Queued => self.version,
            Dispatch::Replay(version) => version,
            Dispatch::Sent(_) => return None,
        };
        pending.dispatch = Dispatch::Sent(version);
        Some(match &pending.action {
            Action::Step(DocumentStep::Edit { changes, origin }) => DocumentRequest::Edit {
                buffer_id,
                sequence: pending.sequence,
                base_version: version,
                changes: changes.clone(),
                origin: origin.clone(),
            },
            Action::Step(DocumentStep::History(action)) => DocumentRequest::History {
                buffer_id,
                sequence: pending.sequence,
                base_version: version,
                action: action.clone(),
            },
            Action::Save { path, .. } => DocumentRequest::Save {
                buffer_id,
                sequence: pending.sequence,
                version,
                path: path.clone(),
            },
            Action::Stage { request, .. } => DocumentRequest::Stage {
                buffer_id,
                sequence: pending.sequence,
                version,
                request: request.clone(),
            },
        })
    }

    fn ensure_view(&mut self, view: u64) {
        if self.views.insert(view) {
            self.text.ensure_view(view);
        }
    }

    fn edit<T>(&mut self, edit: impl FnOnce(&mut TextBuffer) -> T) -> T {
        if !self.text.has_document_steps() {
            self.text.track_changes();
        }
        let result = edit(&mut self.text);
        if !self.text.has_document_steps() {
            self.text.take_document_steps();
        }
        result
    }

    fn remove_view(&mut self, view: u64) {
        if self.views.remove(&view) {
            self.edit(|text| text.remove_view(view));
        }
        for pending in &mut self.pending {
            if let Action::Save { close, .. } = &mut pending.action
                && let Some(CloseTarget::Fullscreen(id)) = *close
                && id == view
            {
                *close = None;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct DocumentUpdate {
    pub(super) notice: Option<String>,
    pub(super) error: Option<zess_error::ErrorReport>,
    pub(super) close: Option<(u64, CloseTarget)>,
    pub(super) saved: Option<(u64, u64)>,
    pub(super) staged: Option<StagedDocument>,
    pub(super) stage_failed: Option<u64>,
}

pub(super) struct StagedDocument {
    pub(super) buffer_id: u64,
    pub(super) advance_view: Option<u64>,
    pub(super) baseline: IndexSnapshot,
    pub(super) predicted_lines: Option<ComparisonLines>,
    pub(super) git_worktree: Result<zess_git::GitStageUpdate, zess_error::ErrorReport>,
}

enum SubscriptionRead {
    Queued,
    Waiting,
    Settled,
}

struct ClosedEdits {
    path: Option<PathBuf>,
    text: String,
}

// The queued command keeps this reservation until completion or cancellation.
// Document stages bypass the command queue, so they check the same reservation.
pub(super) struct CommitReservation {
    _index: Rc<()>,
}

#[derive(Default)]
pub(crate) struct Documents {
    inlay_hints: inlay_hints::InlayHints,
    index: Rc<()>,
    copies: BTreeMap<u64, Replica>,
    retired_sequence: u64,
    closed: BTreeMap<u64, ClosedEdits>,
    // Open documents remain subscribed until their workspace buffer closes.
    subscriptions: BTreeMap<u64, SubscriptionRead>,
    stack_documents: BTreeSet<u64>,
    stream: DocumentStream,
    registers: Registers,
    history: InsertHistory,
}

pub(crate) fn select_with_mouse(
    text: &mut TextBuffer,
    view: u64,
    position: usize,
    extend: bool,
) -> Result<TextEffect> {
    let mode = text.view(view).text_mode();
    if extend && mode != TextMode::Select {
        text.set_text_mode(view, TextMode::Select)?;
    } else if !extend && mode == TextMode::Select {
        text.set_text_mode(view, TextMode::Normal)?;
    }
    text.select_at(view, position, extend);
    Ok(TextEffect::default())
}

pub(crate) fn workspace_relative_document_path<'a>(
    workspace: &str,
    path: &'a str,
) -> Option<Cow<'a, str>> {
    if workspace.is_empty() {
        return None;
    }
    let suffix = path.strip_prefix(workspace.trim_end_matches(['/', '\\']))?;
    let relative = suffix.strip_prefix(['/', '\\'])?;
    if suffix.starts_with('\\') && relative.contains('\\') {
        return Some(relative.replace('\\', "/").into());
    }
    Some(relative.into())
}

fn conflict_notice(buffer: u64) -> String {
    format!(
        "Document {buffer} changed in the workspace. Use :document.keep-local to keep your edits or :document.use-workspace to load the workspace version."
    )
}

impl Documents {
    pub(super) fn registers(&self) -> Registers {
        self.registers.clone()
    }

    pub(crate) fn draft(&self, value: &str) -> TextBuffer {
        let mut text = TextBuffer::new(value);
        text.set_registers(self.registers.clone());
        text.set_insert_history(self.history.clone());
        text
    }

    pub(crate) fn open(&mut self, buffer: u64) {
        self.subscriptions
            .entry(buffer)
            .or_insert(SubscriptionRead::Queued);
    }

    pub(super) fn discard_comparison(&mut self, buffer: u64) {
        self.subscriptions.remove(&buffer);
        self.copies.remove(&buffer);
    }

    pub(super) fn mark_subscribed(&mut self, buffer: u64) {
        if let Some(read) = self.subscriptions.get_mut(&buffer) {
            *read = SubscriptionRead::Settled;
        }
    }

    pub(crate) fn move_view(&mut self, buffer: u64, from: u64, to: u64) {
        if from == to || self.view(buffer, from).is_none() {
            return;
        }
        self.clear_inlay_hints(|view, request| {
            request.buffer_id == buffer && (view == from || view == to)
        });
        let doc = self
            .copies
            .get_mut(&buffer)
            .expect("the source view belongs to a loaded document");
        doc.views.remove(&from);
        doc.views.insert(to);
        doc.edit(|text| text.move_view(from, to));
    }

    pub(crate) fn remove_view(&mut self, view: u64) {
        self.clear_inlay_hints(|id, _| id == view);
        for doc in self.copies.values_mut() {
            doc.remove_view(view);
        }
    }

    pub(crate) fn retain(&mut self, buffers: &[u64]) -> Vec<u64> {
        self.clear_inlay_hints(|_, request| !buffers.contains(&request.buffer_id));
        let mut removed = Vec::new();
        self.subscriptions.retain(|id, _| {
            let keep = buffers.contains(id);
            if !keep {
                removed.push(*id);
            }
            keep
        });
        self.copies.retain(|id, doc| {
            if buffers.contains(id) {
                return true;
            }
            self.retired_sequence = self.retired_sequence.max(doc.last_sequence);
            if doc.has_pending() {
                self.closed.insert(
                    *id,
                    ClosedEdits {
                        path: doc.text.path().map(Path::to_owned),
                        text: doc.text.text(),
                    },
                );
            }
            false
        });
        removed
    }

    pub(crate) const fn has_closed_edits(&self) -> bool {
        !self.closed.is_empty()
    }

    pub(crate) fn closed_notice(&self) -> Option<String> {
        let (buffer, _) = self.closed.first_key_value()?;
        Some(format!(
            "Closed {buffer} · copy :document.keep-local {buffer} · discard :document.use-workspace {buffer}"
        ))
    }

    pub(super) fn conflict_notice(&self) -> Option<String> {
        self.copies.iter().find_map(|(&buffer, doc)| {
            matches!(doc.recovery, Recovery::Conflict(_)).then(|| conflict_notice(buffer))
        })
    }

    pub(crate) fn recover_closed(&mut self, buffer: u64, keep_local: bool) -> Result<String> {
        let edits = self
            .closed
            .get(&buffer)
            .with_context(|| format!("no local edits to recover for closed buffer {buffer}"))?;
        if keep_local {
            self.registers.write('"', vec![edits.text.clone()])?;
            Ok(format!(
                "Copied buffer {buffer} to the unnamed register. Paste with p."
            ))
        } else {
            self.closed.remove(&buffer);
            Ok(format!("Discarded local edits for closed buffer {buffer}."))
        }
    }

    pub(super) fn update_stack_documents(
        &mut self,
        mut buffers: BTreeSet<u64>,
    ) -> Option<zess_protocol::ClientMessage> {
        // Keep the previous entry until its last local edit reaches the server.
        buffers.extend(
            self.copies
                .iter()
                .filter_map(|(&id, doc)| doc.has_pending().then_some(id)),
        );
        if self.stack_documents == buffers {
            return None;
        }
        self.stack_documents = buffers;
        Some(zess_protocol::ClientMessage::Resource {
            request: zess_protocol::resource::ResourceRequest::StackDocuments {
                buffers: self.stack_documents.iter().copied().collect(),
            },
        })
    }

    pub(crate) fn reconnect(&mut self) {
        self.reset_inlay_hints();
        self.stack_documents.clear();
        self.stream = DocumentStream::default();
        for read in self.subscriptions.values_mut() {
            *read = SubscriptionRead::Queued;
        }
        for doc in self.copies.values_mut() {
            doc.reset_dispatch();
            doc.observed = None;
        }
    }

    pub(crate) fn requests(&mut self) -> Vec<DocumentRequest> {
        let mut requests = Vec::new();
        for (&buffer_id, read) in &mut self.subscriptions {
            if matches!(read, SubscriptionRead::Queued) {
                *read = SubscriptionRead::Waiting;
                requests.push(DocumentRequest::Read { buffer_id });
            }
            if let Some(doc) = self.copies.get_mut(&buffer_id)
                && let Some(request) = doc.request(buffer_id)
            {
                requests.extend(request.into_wire_requests());
            }
        }
        requests
    }

    pub(super) fn receive(&mut self, event: DocumentEvent) -> DocumentUpdate {
        let Some(event) = self.stream.receive(event) else {
            return DocumentUpdate::default();
        };
        let buffer = match &event {
            DocumentEvent::Snapshot(snapshot) => snapshot.buffer_id,
            DocumentEvent::Applied { buffer_id, .. }
            | DocumentEvent::Saved { buffer_id, .. }
            | DocumentEvent::StageFailed { buffer_id, .. }
            | DocumentEvent::Staged { buffer_id, .. }
            | DocumentEvent::Conflict { buffer_id, .. }
            | DocumentEvent::Failed { buffer_id, .. } => *buffer_id,
            DocumentEvent::Chunk { .. } => unreachable!("DocumentStream assembles chunked events"),
        };
        let staging = self.is_staging(buffer);
        let mut update = match self.apply_event(event) {
            Ok(update) => update,
            Err(error) => DocumentUpdate {
                error: Some(zess_error::ErrorReport::capture(&error)),
                ..DocumentUpdate::default()
            },
        };
        // An earlier edit's receipt can surface a conflicting snapshot and cancel a queued stage.
        if staging && update.staged.is_none() && !self.is_staging(buffer) {
            update.stage_failed = Some(buffer);
        }
        update
    }

    fn receive_snapshot(&mut self, snapshot: DocumentSnapshot) -> Result<Option<String>> {
        let id = snapshot.buffer_id;
        let Some(read) = self.subscriptions.get_mut(&id) else {
            return Ok(None);
        };
        if self.copies.get(&id).is_some_and(|doc| {
            matches!(doc.reload, Some(Reload::AwaitingSnapshot { version: Some(version) }) if snapshot.version < version)
        }) {
            return Ok(None);
        }
        if matches!(read, SubscriptionRead::Waiting) {
            *read = SubscriptionRead::Settled;
        }
        if let Some(doc) = self.copies.get_mut(&id) {
            let previous = doc.metadata_revision;
            let result = doc.receive_snapshot(snapshot);
            if previous != doc.metadata_revision {
                self.refresh_inlay_hints(id);
            }
            result
        } else {
            let mut doc =
                Replica::new(&snapshot, self.draft(&snapshot.text), self.retired_sequence)?;
            let notice = doc.metadata(&snapshot);
            self.copies.insert(id, doc);
            Ok(notice)
        }
    }

    fn receive_failure(
        &mut self,
        buffer_id: u64,
        sequence: u64,
        error: zess_error::ErrorReport,
    ) -> Result<DocumentUpdate> {
        let mut update = DocumentUpdate::default();
        if sequence == 0 {
            if let Some(read @ SubscriptionRead::Waiting) = self.subscriptions.get_mut(&buffer_id) {
                *read = SubscriptionRead::Settled;
            }
            if let Some(doc) = self.copies.get_mut(&buffer_id)
                && matches!(doc.reload, Some(Reload::AwaitingSnapshot { .. }))
            {
                doc.reload = None;
            }
            update.error = Some(error);
            return Ok(update);
        }
        let Some(doc) = self.copies.get_mut(&buffer_id) else {
            return Ok(update);
        };
        let Some(action) = doc.sent_action(sequence) else {
            return Ok(update);
        };
        match action {
            Action::Step(_) => {
                doc.reset_dispatch();
                doc.recovery = Recovery::AwaitingSnapshot;
                self.subscriptions
                    .insert(buffer_id, SubscriptionRead::Queued);
            }
            Action::Stage { .. } | Action::Save { .. } => {
                doc.pending.pop_front();
                if let Some(snapshot) = doc.observed.take()
                    && doc.observe(snapshot)?
                {
                    update.error = Some(zess_error::ErrorReport {
                        message: conflict_notice(buffer_id),
                        source: Some(Box::new(error)),
                    });
                    return Ok(update);
                }
            }
        }
        update.error = Some(error);
        Ok(update)
    }

    fn receive_stage(
        &mut self,
        buffer_id: u64,
        sequence: u64,
        version: u64,
        baseline: IndexSnapshot,
        git_worktree: Result<zess_git::GitStageUpdate, zess_error::ErrorReport>,
    ) -> Result<DocumentUpdate> {
        let Some(doc) = self.copies.get_mut(&buffer_id) else {
            return Ok(DocumentUpdate::default());
        };
        let Some(Action::Stage {
            view_id,
            cursor,
            history_revision,
            version: staged_version,
            prediction,
            ..
        }) = doc.sent_action(sequence)
        else {
            return Ok(DocumentUpdate::default());
        };
        let predicted_lines = match prediction {
            StagePrediction::Ready(predicted) if *predicted.text == baseline.text => {
                Some(predicted.lines.clone())
            }
            _ => None,
        };
        let advance_view = (*staged_version == doc.text.version()
            && doc.views.contains(view_id)
            && Some(doc.text.view(*view_id).cursor()) == *cursor)
            .then_some(*view_id);
        let conflicted = doc.complete_save(version, *history_revision)?;
        Ok(DocumentUpdate {
            staged: Some(StagedDocument {
                buffer_id,
                advance_view: advance_view.filter(|_| !conflicted),
                baseline,
                predicted_lines,
                git_worktree,
            }),
            notice: conflicted.then(|| conflict_notice(buffer_id)),
            ..DocumentUpdate::default()
        })
    }

    fn apply_event(&mut self, event: DocumentEvent) -> Result<DocumentUpdate> {
        let mut update = DocumentUpdate::default();
        update.notice = match event {
            DocumentEvent::Snapshot(snapshot) => self.receive_snapshot(snapshot)?,
            DocumentEvent::Applied {
                buffer_id,
                sequence,
                version,
                modified,
            } => {
                let Some(doc) = self.copies.get_mut(&buffer_id) else {
                    return Ok(update);
                };
                if !matches!(doc.sent_action(sequence), Some(Action::Step(_))) {
                    return Ok(update);
                }
                doc.complete(version, modified)?
                    .then(|| conflict_notice(buffer_id))
            }
            DocumentEvent::Saved {
                buffer_id,
                sequence,
                version,
            } => {
                let Some(doc) = self.copies.get_mut(&buffer_id) else {
                    return Ok(update);
                };
                let Some(&Action::Save {
                    close,
                    history_revision,
                    ..
                }) = doc.sent_action(sequence)
                else {
                    return Ok(update);
                };
                let conflicted = doc.complete_save(version, history_revision)?;
                if !conflicted {
                    update.saved = Some((buffer_id, sequence));
                }
                if let Some(close) = close
                    && !conflicted
                    && !doc.modified()
                {
                    update.close = Some((buffer_id, close));
                }
                conflicted.then(|| conflict_notice(buffer_id))
            }
            DocumentEvent::StageFailed {
                buffer_id,
                sequence,
                version,
                error,
            } => {
                let Some(doc) = self.copies.get_mut(&buffer_id) else {
                    return Ok(update);
                };
                let Some(&Action::Stage {
                    history_revision, ..
                }) = doc.sent_action(sequence)
                else {
                    return Ok(update);
                };
                update.error = Some(error);
                doc.complete_save(version, history_revision)?
                    .then(|| conflict_notice(buffer_id))
            }
            DocumentEvent::Staged {
                buffer_id,
                sequence,
                version,
                snapshot,
                git_worktree,
            } => {
                return self.receive_stage(buffer_id, sequence, version, snapshot, git_worktree);
            }
            DocumentEvent::Conflict {
                buffer_id,
                sequence,
                current,
            } => {
                let Some(doc) = self.copies.get_mut(&buffer_id) else {
                    return Ok(update);
                };
                if doc.sent_action(sequence).is_none() {
                    return Ok(update);
                }
                doc.reset_dispatch();
                doc.observed = None;
                doc.metadata(&current);
                doc.recovery = Recovery::Conflict(current);
                Some(conflict_notice(buffer_id))
            }
            DocumentEvent::Failed {
                buffer_id,
                sequence,
                error,
            } => return self.receive_failure(buffer_id, sequence, error),
            DocumentEvent::Chunk { .. } => unreachable!("DocumentStream assembles chunked events"),
        };
        Ok(update)
    }

    pub(crate) fn contains(&self, buffer: u64) -> bool {
        self.copies.contains_key(&buffer)
    }

    pub(crate) fn is_waiting_for_document(&self, buffer: u64) -> bool {
        !self.copies.contains_key(&buffer)
            && self
                .subscriptions
                .get(&buffer)
                .is_some_and(|read| !matches!(read, SubscriptionRead::Settled))
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.copies
            .values()
            .any(|doc| doc.has_pending() || doc.reload.is_some())
    }

    pub(crate) fn command_ready(&self, buffer: u64) -> bool {
        self.copies.get(&buffer).is_none_or(Replica::command_ready)
    }

    pub(super) fn workspace_command_ready(&self) -> bool {
        // Reloads awaiting dispatch follow the command queue's order.
        !self.has_closed_edits() && self.copies.values().all(Replica::command_ready)
    }

    pub(crate) fn workspace_sources_ready<'a>(
        &self,
        workspace: &str,
        paths: &(impl Iterator<Item = &'a str> + Clone),
        reload_follows: impl Fn(u64) -> bool,
    ) -> bool {
        if paths.clone().next().is_none() {
            return true;
        }
        let reads_document = |path: &Path| {
            path.to_str()
                .and_then(|path| workspace_relative_document_path(workspace, path))
                .is_some_and(|path| paths.clone().any(|target| target == path.as_ref()))
        };
        !self.copies.iter().any(|(&buffer, doc)| {
            // Save As may change which document owns a target path once the server resolves it.
            doc.pending
                .iter()
                .any(|pending| matches!(pending.action, Action::Save { path: Some(_), .. }))
                || (doc.text.path().is_some_and(reads_document)
                    && (!doc.command_ready()
                        || (doc.reload.is_some() && !reload_follows(buffer))
                        || !matches!(doc.recovery, Recovery::Ready)))
        }) && !self
            .closed
            .values()
            .any(|edits| edits.path.as_deref().is_some_and(reads_document))
    }

    pub(crate) fn is_reloading(&self, buffer: u64) -> bool {
        self.copies
            .get(&buffer)
            .is_some_and(|doc| doc.reload.is_some())
    }

    pub(super) fn queue_reload(&mut self, buffer: u64) -> Result<()> {
        let doc = self
            .copies
            .get_mut(&buffer)
            .context("document has not loaded")?;
        ensure!(
            matches!(doc.recovery, Recovery::Ready),
            "resolve the document conflict before reloading"
        );
        let path = doc
            .text
            .path()
            .context("buffer has no file name")?
            .to_str()
            .context("buffer path is not valid UTF-8")?
            .to_owned();
        doc.queue_recorded_steps();
        let base = doc
            .pending
            .back()
            .map_or(ReloadBase::Accepted(doc.version), |pending| {
                ReloadBase::Predecessor(pending.sequence)
            });
        doc.reload = Some(Reload::Queued { path, base });
        Ok(())
    }

    pub(super) fn reload_ready(&self, buffer: u64) -> bool {
        self.copies
            .get(&buffer)
            .is_none_or(|doc| matches!(doc.recovery, Recovery::Conflict(_)) || doc.command_ready())
    }

    pub(super) fn reload_action(&self, buffer: u64) -> Result<CommandAction> {
        let doc = self
            .copies
            .get(&buffer)
            .context("document has not loaded")?;
        ensure!(
            matches!(doc.recovery, Recovery::Ready),
            "resolve the document conflict before reloading"
        );
        let Some(Reload::Queued {
            path,
            base: ReloadBase::Accepted(version),
        }) = &doc.reload
        else {
            anyhow::bail!("preceding document changes were not accepted; refresh before reloading");
        };
        Ok(CommandAction::ReloadDocument {
            buffer_id: buffer,
            path: path.clone(),
            version: *version,
        })
    }

    pub(super) fn cancel_queued_reload(&mut self, buffer: u64) {
        if let Some(doc) = self.copies.get_mut(&buffer)
            && matches!(doc.reload, Some(Reload::Queued { .. }))
        {
            doc.reload = None;
        }
    }

    // Both explicit reload and force-close can replace the entire replica.
    pub(super) fn reload_submitted(&mut self, buffer: u64) {
        if let Some(doc) = self.copies.get_mut(&buffer) {
            doc.reload = Some(Reload::Submitted);
        }
    }

    pub(super) fn reload_result(&mut self, buffer: u64, version: Option<u64>) {
        if let Some(doc) = self.copies.get_mut(&buffer)
            && matches!(doc.reload, Some(Reload::Submitted))
        {
            // Results and snapshots share the same ordered connection. A snapshot
            // received after the result reflects the completed command.
            // Read explicitly because reload can leave the document version unchanged.
            doc.reload = Some(Reload::AwaitingSnapshot { version });
            self.subscriptions.insert(buffer, SubscriptionRead::Queued);
        }
    }

    pub(crate) fn resolve(&mut self, buffer: u64, keep_local: bool) -> Result<()> {
        let doc = self
            .copies
            .get_mut(&buffer)
            .context("document has not loaded")?;
        ensure!(
            matches!(doc.recovery, Recovery::Conflict(_)),
            "no document conflict to resolve"
        );
        let Recovery::Conflict(remote) = std::mem::replace(&mut doc.recovery, Recovery::Ready)
        else {
            unreachable!()
        };
        doc.text.take_document_steps();
        doc.pending.clear();
        doc.observed = None;
        let local = keep_local.then(|| {
            let views = doc
                .views
                .iter()
                .map(|&id| (id, doc.text.view(id).workspace_state()))
                .collect::<Vec<_>>();
            (doc.text.text(), views)
        });
        doc.applied_snapshot(&remote)?;
        if let Some((local, views)) = local
            && local != remote.text
        {
            doc.text.track_changes();
            doc.text.replace_from_replica(&local);
            for step in doc.text.take_document_steps() {
                doc.queue(Action::Step(step));
            }
            for (id, state) in views {
                doc.text.restore_workspace_view(id, &state)?;
            }
        }
        Ok(())
    }

    pub(crate) fn edit(
        &mut self,
        buffer: u64,
        view: u64,
        edit: impl FnOnce(&mut TextBuffer) -> Result<TextEffect>,
    ) -> Result<TextEffect> {
        let doc = self
            .copies
            .get_mut(&buffer)
            .context("document has not loaded")?;
        doc.ensure_view(view);
        doc.edit(edit)
    }

    pub(crate) fn text(&self, buffer: u64) -> Option<&TextBuffer> {
        Some(&self.copies.get(&buffer)?.text)
    }

    pub(crate) fn text_mut(&mut self, buffer: u64) -> Option<&mut TextBuffer> {
        Some(&mut self.copies.get_mut(&buffer)?.text)
    }

    pub(super) fn language_source(&self, pane: DocumentPane) -> Option<LanguageSource> {
        let doc = self.copies.get(&pane.buffer_id)?;
        Some(LanguageSource {
            pane,
            revision: doc.text.version(),
            metadata_revision: doc.metadata_revision,
        })
    }

    pub(super) fn synchronized_version(&self, buffer: u64) -> Option<u64> {
        let replica = self.copies.get(&buffer)?;
        replica.command_ready().then_some(replica.version)
    }

    pub(crate) fn edit_existing_view<T>(
        &mut self,
        buffer: u64,
        view: u64,
        edit: impl FnOnce(&mut TextBuffer) -> T,
    ) -> Option<T> {
        let doc = self.copies.get_mut(&buffer)?;
        doc.views.contains(&view).then(|| doc.edit(edit))
    }

    pub(crate) fn yank(&self, register: char, values: Vec<String>) -> Result<Option<String>> {
        self.registers.write(register, values)
    }

    pub(crate) fn poll_syntax(&mut self) -> bool {
        let mut changed = false;
        for doc in self.copies.values_mut() {
            changed |= doc.text.poll_syntax();
        }
        changed
    }

    fn edit_input(
        &mut self,
        buffer: u64,
        view: u64,
        edit: impl FnOnce(&mut TextBuffer) -> Result<TextEffect>,
    ) -> Result<TextEffect> {
        if self.is_reloading(buffer) {
            return Ok(TextEffect::default());
        }
        self.edit(buffer, view, edit)
    }

    pub(crate) fn execute(
        &mut self,
        buffer: u64,
        view: u64,
        command: TextCommand,
    ) -> Result<TextEffect> {
        self.edit_input(buffer, view, |text| text.execute(view, command))
    }

    pub(crate) fn input(&mut self, buffer: u64, view: u64, key: &str) -> Result<TextEffect> {
        self.edit_input(buffer, view, |text| text.input_text(view, key))
    }

    pub(crate) fn paste(&mut self, buffer: u64, view: u64, value: &str) -> Result<TextEffect> {
        self.edit_input(buffer, view, |text| text.paste_text(view, value))
    }

    pub(super) fn save(
        &mut self,
        buffer: u64,
        path: Option<String>,
        close: Option<CloseTarget>,
    ) -> Result<u64> {
        let doc = self
            .copies
            .get_mut(&buffer)
            .context("document has not loaded")?;
        ensure!(!doc.text.readonly(), "buffer is read-only");
        ensure!(
            matches!(doc.recovery, Recovery::Ready),
            "resolve the document conflict before saving"
        );
        let history_revision = doc.prepare_write();
        doc.queue(Action::Save {
            path,
            close,
            history_revision,
        });
        Ok(doc.last_sequence)
    }

    pub(super) fn save_pending(&self, buffer: u64, sequence: u64) -> bool {
        self.copies.get(&buffer).is_some_and(|doc| {
            matches!(doc.recovery, Recovery::Ready)
                && doc
                    .pending
                    .iter()
                    .any(|pending| pending.sequence == sequence)
        })
    }

    pub(super) fn reserve_index_for_commit(&self) -> CommitReservation {
        CommitReservation {
            _index: self.index.clone(),
        }
    }

    pub(super) fn check_index_write(&self) -> Result<()> {
        ensure!(
            Rc::strong_count(&self.index) == 1,
            "wait for the pending commit to finish before updating the Git index"
        );
        Ok(())
    }

    pub(super) fn check_stage(&self, buffer_id: u64) -> Result<()> {
        self.check_index_write()?;
        let doc = self
            .copies
            .get(&buffer_id)
            .context("document has not loaded")?;
        ensure!(!doc.text.readonly(), "buffer is read-only");
        ensure!(doc.reload.is_none(), "wait for the document to reload");
        ensure!(
            matches!(doc.recovery, Recovery::Ready),
            "resolve the document conflict before staging"
        );
        ensure!(
            !doc.is_staging(),
            "wait for Git to finish staging this file"
        );
        Ok(())
    }

    pub(super) fn stage(
        &mut self,
        pane: DocumentPane,
        path: &str,
        request: DocumentStage,
        baseline: String,
    ) -> Result<()> {
        let cursor = self.position(pane.buffer_id, pane.view_id);
        self.check_stage(pane.buffer_id)?;
        let doc = self
            .copies
            .get_mut(&pane.buffer_id)
            .expect("the stage target is loaded");
        let history_revision = doc.prepare_write();
        doc.queue(Action::Stage {
            path: path.into(),
            request,
            history_revision,
            version: doc.text.version(),
            prediction: StagePrediction::Queued {
                baseline,
                contents: doc.text.text(),
            },
            view_id: pane.view_id,
            cursor,
        });
        Ok(())
    }

    pub(crate) fn is_staging(&self, buffer: u64) -> bool {
        self.copies
            .get(&buffer)
            .is_some_and(|doc| matches!(doc.recovery, Recovery::Ready) && doc.is_staging())
    }

    pub(crate) fn pending_stages(
        &self,
    ) -> impl Iterator<Item = (u64, &str, Option<&OptimisticIndex>)> {
        self.copies.iter().filter_map(|(&buffer, doc)| {
            if !matches!(doc.recovery, Recovery::Ready) {
                return None;
            }
            doc.pending.iter().find_map(|pending| {
                let Action::Stage {
                    path, prediction, ..
                } = &pending.action
                else {
                    return None;
                };
                let index = match prediction {
                    StagePrediction::Ready(index) => Some(index.as_ref()),
                    _ => None,
                };
                Some((buffer, path.as_str(), index))
            })
        })
    }

    pub(crate) fn optimistic_index(&self, buffer: u64) -> Option<&Rc<OptimisticIndex>> {
        let doc = self.copies.get(&buffer)?;
        if !matches!(doc.recovery, Recovery::Ready) {
            return None;
        }
        doc.pending
            .iter()
            .find_map(|pending| match &pending.action {
                Action::Stage {
                    prediction: StagePrediction::Ready(index),
                    ..
                } => Some(index),
                _ => None,
            })
    }

    pub(super) fn poll_optimistic_indexes(
        &mut self,
        stage_head: impl Fn(u64, &Documents, &str) -> Option<String>,
    ) -> bool {
        let mut changed = false;
        let mut jobs = Vec::new();
        for (&buffer, doc) in &self.copies {
            if !matches!(doc.recovery, Recovery::Ready) {
                continue;
            }
            for (position, pending) in doc.pending.iter().enumerate() {
                let Action::Stage { prediction, .. } = &pending.action else {
                    continue;
                };
                let head = match prediction {
                    StagePrediction::Queued { baseline, .. } => stage_head(buffer, self, baseline),
                    StagePrediction::Running(_) => None,
                    StagePrediction::Ready(_) | StagePrediction::Unavailable => break,
                };
                jobs.push((buffer, position, head));
                break;
            }
        }
        for (buffer, position, head) in jobs {
            let doc = self.copies.get_mut(&buffer).unwrap();
            let pending = &mut doc.pending[position];
            let Action::Stage {
                request,
                version,
                prediction,
                ..
            } = &mut pending.action
            else {
                unreachable!("only staged document requests have predictions");
            };
            match prediction {
                StagePrediction::Queued { baseline, contents } => {
                    changed = true;
                    let baseline = std::mem::take(baseline);
                    let contents = std::mem::take(contents);
                    let changes = request.changes.clone();
                    let (tx, rx) = mpsc::channel();
                    *prediction = StagePrediction::Running(rx);
                    thread::spawn(move || {
                        let Ok(text) = stage_changes(&baseline, &contents, &changes) else {
                            return;
                        };
                        let staged =
                            StagedLines::compare(head.as_ref().unwrap_or(&baseline), &text);
                        let unstaged = compare_lines(&text, &contents);
                        let _ = tx.send(PredictedChanges {
                            baseline,
                            head,
                            text,
                            staged,
                            unstaged,
                        });
                    });
                }
                StagePrediction::Running(receiver) => match receiver.try_recv() {
                    Ok(result) => {
                        let lines = ComparisonLines::default();
                        let has_unstaged = !result.unstaged.is_empty();
                        if *version == doc.text.version() {
                            lines.set_changes(&doc.text, result.unstaged);
                        }
                        *prediction = StagePrediction::Ready(Rc::new(OptimisticIndex {
                            sequence: pending.sequence,
                            expected: request.index.clone(),
                            baseline: Arc::new(result.baseline),
                            head: result.head.map(Arc::new),
                            text: Arc::new(result.text),
                            staged: result.staged,
                            has_unstaged,
                            lines,
                        }));
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        *prediction = StagePrediction::Unavailable;
                    }
                },
                StagePrediction::Ready(_) | StagePrediction::Unavailable => {}
            }
        }
        changed
    }

    pub(crate) fn render(
        &mut self,
        pane: DocumentPane,
        width: usize,
        height: usize,
        focused: bool,
        wrap_indicator: Option<&str>,
    ) -> Option<RenderResult> {
        let doc = self.copies.get_mut(&pane.buffer_id)?;
        doc.ensure_view(pane.view_id);
        Some(if let Some(indicator) = wrap_indicator {
            doc.text
                .render_wrapped(pane.view_id, width, height, focused, indicator)
        } else {
            doc.text.render(pane.view_id, width, height, focused)
        })
    }

    pub(crate) fn text_for_view(&mut self, pane: DocumentPane) -> Option<&mut TextBuffer> {
        let doc = self.copies.get_mut(&pane.buffer_id)?;
        doc.ensure_view(pane.view_id);
        Some(&mut doc.text)
    }

    pub(crate) fn line_count(&self, buffer: u64) -> Option<usize> {
        Some(self.copies.get(&buffer)?.text.line_count())
    }

    pub(crate) fn modified(&self, buffer: u64) -> Option<bool> {
        self.copies.get(&buffer).map(Replica::modified)
    }

    pub(crate) fn is_modified(&self, id: u64, state: &zess_protocol::SessionSnapshot) -> bool {
        self.modified(id).unwrap_or_else(|| {
            state
                .buffers
                .iter()
                .any(|buffer| buffer.id == id && buffer.modified)
        })
    }

    fn view(&self, buffer: u64, view: u64) -> Option<&zess_text::TextView> {
        let doc = self.copies.get(&buffer)?;
        doc.views.contains(&view).then(|| doc.text.view(view))
    }

    pub(crate) fn mode(&self, buffer: u64, view: u64) -> Option<&str> {
        Some(self.view(buffer, view)?.mode())
    }

    pub(super) fn command_count(&self, buffer: u64, view: u64) -> CommandCount {
        self.view(buffer, view)
            .map_or_else(CommandCount::default, zess_text::TextView::command_count)
    }

    pub(crate) fn position(&self, buffer: u64, view: u64) -> Option<(usize, usize)> {
        Some(self.view(buffer, view)?.cursor())
    }

    pub(super) fn language_jump_source(&mut self, pane: DocumentPane) -> Option<(usize, usize)> {
        let doc = self.copies.get_mut(&pane.buffer_id)?;
        doc.ensure_view(pane.view_id);
        doc.text.cancel_pending_command(pane.view_id);
        Some(doc.text.view(pane.view_id).cursor())
    }

    pub(crate) fn selection_count(&self, buffer: u64, view: u64) -> Option<usize> {
        Some(self.view(buffer, view)?.selection_count())
    }

    pub(crate) fn restore_view(
        &mut self,
        buffer: u64,
        view: u64,
        state: &DocumentViewState,
    ) -> Result<()> {
        let doc = self
            .copies
            .get_mut(&buffer)
            .context("document has not loaded")?;
        doc.ensure_view(view);
        doc.text.restore_workspace_view(view, state)
    }

    pub(super) fn restore_deferred_view(
        &mut self,
        buffer: u64,
        view: u64,
        mut state: DocumentViewState,
    ) -> Result<()> {
        let text = self.text(buffer).context("document has not loaded")?;
        let length = text.rope().len_chars();
        for range in &mut state.ranges {
            range.anchor = range.anchor.min(length);
            range.head = range.head.min(length);
        }
        self.restore_view(buffer, view, &state)
    }

    pub(crate) fn view_state(&self, buffer: u64, view: u64) -> Option<DocumentViewState> {
        Some(self.view(buffer, view)?.workspace_state())
    }
}
