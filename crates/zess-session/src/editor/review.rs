use super::*;
use anyhow::ensure;
use zess_plugin::review::{ReviewDraft, ReviewQuote, ReviewSource, ThreadId};
use zess_protocol::CommandOutcome;
use zess_protocol::workspace_view::{WorkspaceDraft, WorkspaceDraftTarget, WorkspaceView};
use zess_services::{ReviewLocation, ReviewSourceTask};

enum Handoff {
    Offered,
    Claimed,
}

// The draft and its page layout stay together in the owner's saved WorkspaceView.
pub(super) struct DeferredPageEditor {
    owner: String,
    handoff: Handoff,
}

#[derive(Default)]
pub(super) struct ReviewDrafts {
    editing: Option<WorkspaceDraft>,
    queued: Vec<ReviewDraft>,
}

impl ReviewDrafts {
    fn is_empty(&self) -> bool {
        self.editing.is_none() && self.queued.is_empty()
    }
}

impl ClientState {
    pub(super) fn has_review_drafts(&self) -> bool {
        self.review_drafts
            .as_ref()
            .is_some_and(|drafts| !drafts.is_empty())
    }

    pub(super) fn discard_review_drafts(&mut self) {
        if let Some(drafts) = &mut self.review_drafts {
            *drafts = ReviewDrafts::default();
        }
    }
}

pub(super) struct PendingJump {
    operation: String,
    thread: ThreadId,
    task: ReviewSourceTask,
}

fn verify_lines(quote: &ReviewQuote, contents: &helix_core::Rope) -> Result<()> {
    ensure!(
        quote.end_line <= contents.len_lines(),
        "the quoted lines no longer exist"
    );
    let from = contents.line_to_char(quote.start_line - 1);
    let to = contents.line_to_char(quote.end_line);
    ensure!(
        contents.slice(from..to) == quote.code.as_str(),
        "the quoted lines have changed"
    );
    Ok(())
}

impl Session {
    pub(crate) fn other_drafts(&self, client: &str) -> bool {
        self.other_review_drafts()
            || self
                .deferred_page_editors
                .iter()
                .any(|entry| entry.owner != client)
    }

    pub(super) fn other_review_drafts(&self) -> bool {
        !self.detached_reviews.is_empty()
            || self
                .parked_clients
                .values()
                .any(ClientState::has_review_drafts)
    }

    fn offered_review_editor(&self) -> bool {
        self.detached_reviews
            .front()
            .is_some_and(|drafts| drafts.editing.is_some())
    }

    pub(crate) fn has_deferred_page_editor(&self, client: &str) -> bool {
        self.deferred_page_editors
            .iter()
            .any(|entry| entry.owner == client)
    }

    pub(crate) fn resume_page_editor(&mut self, client: &str, initial_documents: bool) -> bool {
        if let Some(entry) = self
            .deferred_page_editors
            .iter_mut()
            .find(|entry| entry.owner == client)
        {
            if !initial_documents {
                return false;
            }
            entry.handoff = Handoff::Claimed;
        }
        true
    }

    pub(crate) fn claim_page_editor(&mut self, client: &str) -> Option<String> {
        if self.offered_review_editor() {
            return None;
        }
        let entry = self
            .deferred_page_editors
            .iter_mut()
            .find(|entry| matches!(entry.handoff, Handoff::Offered))?;
        entry.handoff = Handoff::Claimed;
        Some(std::mem::replace(&mut entry.owner, client.to_owned()))
    }

    pub(crate) fn finish_page_editor(&mut self, client: &str) -> bool {
        let Some(index) = self
            .deferred_page_editors
            .iter()
            .position(|entry| entry.owner == client)
        else {
            return false;
        };
        self.deferred_page_editors.remove(index);
        true
    }

    pub(crate) fn attach_review_drafts(
        &mut self,
        initial_documents: bool,
        workspace_view: Option<&WorkspaceView>,
    ) -> bool {
        // Only a terminal restoring the initial documents can resume an editing layer.
        // Management probes attach without them and must not take a terminal's drafts.
        if !initial_documents {
            if self.client_state.has_review_drafts() {
                return false;
            }
            self.client_state.review_drafts = None;
            return true;
        }
        let editor_occupied =
            workspace_view.is_some_and(|view| view.draft.is_some()) && self.offered_review_editor();
        self.client_state.review_drafts.get_or_insert_with(|| {
            if editor_occupied {
                ReviewDrafts::default()
            } else {
                self.detached_reviews.pop_front().unwrap_or_default()
            }
        });
        true
    }

    pub(crate) fn detach_workspace_drafts(&mut self, client: &str, offers_page_editor: bool) {
        if let Some(entry) = self
            .deferred_page_editors
            .iter_mut()
            .find(|entry| entry.owner == client)
        {
            entry.handoff = Handoff::Offered;
        } else if offers_page_editor
            && (self.offered_review_editor()
                || self
                    .deferred_page_editors
                    .iter()
                    .any(|entry| matches!(entry.handoff, Handoff::Offered)))
        {
            self.deferred_page_editors.push_back(DeferredPageEditor {
                owner: client.to_owned(),
                handoff: Handoff::Offered,
            });
        }

        if let Some(drafts) = &mut self.client_state.review_drafts
            && !drafts.is_empty()
        {
            self.detached_reviews.push_back(std::mem::take(drafts));
        }
    }

    pub(crate) fn save_workspace_drafts(
        &mut self,
        client: &str,
        view: &mut WorkspaceView,
    ) -> Result<bool> {
        let editing = view
            .draft
            .take_if(|draft| matches!(draft.target, WorkspaceDraftTarget::Review(_)));
        let queued = std::mem::take(&mut view.review_drafts);
        let next = ReviewDrafts { editing, queued };
        let Some(current) = &mut self.client_state.review_drafts else {
            ensure!(
                next.is_empty(),
                "review drafts require an interactive terminal"
            );
            return Ok(false);
        };
        let changed = current.is_empty() != next.is_empty();
        *current = next;
        let finished = view.draft.is_none() && self.finish_page_editor(client);
        Ok(changed || finished)
    }

    pub(crate) fn restored_workspace_view(
        &self,
        view: Option<&WorkspaceView>,
    ) -> Option<WorkspaceView> {
        let mut view = view.cloned();
        if let Some(drafts) = &self.client_state.review_drafts
            && !drafts.is_empty()
        {
            let view = view.get_or_insert_default();
            if let Some(editing) = &drafts.editing {
                view.draft = Some(editing.clone());
            }
            view.review_drafts.clone_from(&drafts.queued);
        }
        view
    }

    pub(super) fn publish_review(&mut self, drafts: &[ReviewDraft]) -> Result<()> {
        let current = self
            .client_state
            .review_drafts
            .as_mut()
            .context("publishing requires an interactive terminal")?;
        ensure!(
            current.queued.starts_with(drafts),
            "the saved review drafts have changed"
        );
        self.builtins.review.borrow_mut().publish(drafts.to_vec())?;
        current.queued.drain(..drafts.len());
        Ok(())
    }

    pub(crate) fn call_cli(
        &mut self,
        namespace: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<Value> {
        self.scripts
            .as_ref()
            .context("plugin runtime unavailable")?
            .call_cli(namespace, args, stdin)
    }

    pub(super) fn start_review_jump(&mut self, thread: ThreadId) -> Result<CommandOutcome> {
        let operation = self
            .client_state
            .current_operation
            .clone()
            .context("review navigation requires an operation")?;
        let quote = self.builtins.review.borrow().quote(thread)?.clone();
        let live = matches!(&quote.source, ReviewSource::Document { path }
            if self.workspace_document_at(&self.workspace.join(path))
                .and_then(|id| self.document(id))
                .is_some_and(TextBuffer::modified));
        let task = self
            .services
            .borrow_mut()
            .start_review_source(quote, live)?;
        self.cancel_review_jump();
        self.client_state
            .pending_operations
            .insert(operation.clone());
        self.client_state.review_jump = Some(PendingJump {
            operation,
            thread,
            task,
        });
        Ok(CommandOutcome::Applied)
    }

    pub(crate) fn cancel_review_jump(&mut self) {
        if let Some(jump) = self.client_state.review_jump.take() {
            self.finish_operation(
                jump.operation,
                CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message("review navigation cancelled"),
                },
            );
        }
    }

    pub(super) fn poll_review_jump(&mut self) {
        let Some(jump) = &self.client_state.review_jump else {
            return;
        };
        let result = match jump.task.poll() {
            Ok(None) => return,
            Ok(Some(location)) => Ok(location),
            Err(error) => Err(error),
        };
        let jump = self
            .client_state
            .review_jump
            .take()
            .expect("the completed review task still owns this jump");
        let outcome = result
            .and_then(|location| self.open_review_location(jump.thread, location))
            .unwrap_or_else(|error| CommandOutcome::Failed {
                error: zess_error::ErrorReport::capture(&error),
            });
        self.finish_operation(jump.operation, outcome);
    }

    fn open_review_location(
        &mut self,
        thread: ThreadId,
        location: ReviewLocation,
    ) -> Result<CommandOutcome> {
        let review = Rc::clone(&self.builtins.review);
        let review = review.borrow();
        let quote = review.quote(thread)?;
        let buffer_id = match location {
            ReviewLocation::Live(path) => {
                let buffer = self
                    .workspace_document_at(&path)
                    .context("the quoted document is no longer open")?;
                verify_lines(quote, self.document(buffer).unwrap().rope())?;
                buffer
            }
            ReviewLocation::File { path, contents } => {
                verify_lines(quote, &contents)?;
                if let Some(buffer) = self.workspace_document_at(&path) {
                    verify_lines(quote, self.document(buffer).unwrap().rope())?;
                    buffer
                } else {
                    let watch = files::FileWatch::new(&path, &mut self.services.borrow_mut())?;
                    let text = TextBuffer::from_saved_file(
                        &path,
                        path.clone(),
                        contents,
                        self.services.borrow().file_system(),
                        self.syntax_provider.clone(),
                    );
                    self.register_file_buffer(text, watch)
                }
            }
            ReviewLocation::Snapshot(snapshot) => {
                self.snapshot_buffer(snapshot, SnapshotPresentation::Editor)
            }
        };
        self.register_workspace_buffer(buffer_id);
        let version = self
            .document(buffer_id)
            .expect("review navigation opens a text document")
            .document_version();
        Ok(CommandOutcome::ReviewSourceOpened {
            buffer_id,
            version,
            start_line: quote.start_line,
            end_line: quote.end_line,
        })
    }
}
