use super::*;
use zess_plugin::review::{REVIEW_KIND, ReviewDraft, ReviewDraftTarget, ThreadId};
use zess_protocol::workspace_view::WorkspaceDraftTarget;

#[derive(Default)]
enum Publication {
    #[default]
    Idle,
    Queued,
    Submitted(usize),
}

#[derive(Default)]
pub(super) struct ReviewDrafts {
    pub(super) drafts: Vec<ReviewDraft>,
    publication: Publication,
}

impl ReviewDrafts {
    pub(super) const fn publishing(&self) -> bool {
        matches!(self.publication, Publication::Submitted(_))
    }

    fn publish(&mut self) -> Result<CommandAction> {
        ensure!(
            matches!(self.publication, Publication::Idle),
            "Review publication is already in progress"
        );
        ensure!(!self.drafts.is_empty(), "No review drafts to publish");
        self.publication = Publication::Queued;
        Ok(CommandAction::PublishReview {
            drafts: self.drafts.clone(),
        })
    }
}

impl Workbench {
    pub(crate) const fn review_submitted(&mut self, count: usize) {
        self.review.publication = Publication::Submitted(count);
    }

    pub(crate) fn review_result(&mut self, success: bool) {
        // The editing layer and drafts appended after :review-send belong to the next batch.
        if let Publication::Submitted(count) = std::mem::take(&mut self.review.publication)
            && success
        {
            self.review.drafts.drain(..count);
        }
    }

    fn editing_review(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| matches!(draft.target, WorkspaceDraftTarget::Review(_)))
    }

    pub(super) fn review_exit_notice(&self) -> Option<&'static str> {
        if self.editing_review() {
            Some("Save the review draft with :w or discard it with :q! before quitting.")
        } else if !self.review.drafts.is_empty() {
            Some("Unpublished review drafts. Publish with :review-send or detach to resume later.")
        } else {
            None
        }
    }

    fn review_thread(&self) -> Result<ThreadId> {
        ensure!(
            matches!(self.active_surface(), PaneSurface::Page)
                && self.pages.kind() == Some(REVIEW_KIND),
            "Open :review and select a thread"
        );
        self.pages
            .primary_item()
            .context("Select a review thread")?
            .parse()
    }

    pub(super) fn review_command(
        &mut self,
        command: ReviewCommand,
        state: &SessionSnapshot,
        effects: &mut Vec<Effect>,
    ) -> Result<()> {
        ensure!(
            self.draft.is_none(),
            "Save or discard the current draft first"
        );
        match command {
            ReviewCommand::Comment => {
                let quote = self.selected_lines(state)?;
                self.open_draft(
                    WorkspaceDraftTarget::Review(ReviewDraftTarget::New(quote)),
                    "",
                )?;
            }
            ReviewCommand::Reply => {
                let thread = self.review_thread()?;
                self.open_draft(
                    WorkspaceDraftTarget::Review(ReviewDraftTarget::Reply(thread)),
                    "",
                )?;
            }
            ReviewCommand::Jump => {
                let thread = self.review_thread()?;
                let pane = self.active_pane().context("No active pane")?;
                effects.push(Effect::DocumentJump {
                    source: self.jump_source(pane),
                    action: CommandAction::OpenReviewSource { thread },
                });
            }
            ReviewCommand::Send => {
                effects.push(Effect::Command(self.review.publish()?));
            }
        }
        Ok(())
    }
}
