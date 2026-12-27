mod cli;
mod inbox;
#[cfg(test)]
mod tests;

use std::{cell::RefCell, num::NonZeroUsize, rc::Rc};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use zess_plugin::{
    CommandScope, HostRequest, ModeId, PluginRegistrar,
    review::{REVIEW_KIND, ReviewCommand, ReviewDraft, ReviewDraftTarget, ReviewQuote, ThreadId},
};

use super::{browser, register_action_command};

pub(super) fn register(registry: &mut dyn PluginRegistrar, review: &Rc<RefCell<Review>>) {
    registry.buffer(REVIEW_KIND, review.clone());
    let shared = Rc::clone(review);
    registry.register_cli(
        REVIEW_KIND,
        Rc::new(move |args, input| shared.borrow_mut().call(args, input)),
    );

    registry.scope(REVIEW_KIND, "Review inbox");
    registry.mode_id(REVIEW_KIND, ModeId::FILTER);
    registry.command(
        REVIEW_KIND,
        "Open the review inbox",
        CommandScope::Workspace,
        HostRequest::OpenBuffer {
            focus: true,
            kind: REVIEW_KIND.into(),
            argument: serde_json::json!({}),
        },
    );
    register_action_command(
        registry,
        ReviewCommand::Comment.id(),
        "Draft a comment on the selected lines",
        CommandScope::Workspace,
    );
    register_action_command(
        registry,
        ReviewCommand::Send.id(),
        "Publish queued review comments",
        CommandScope::Workspace,
    );

    browser::register_preview(registry, REVIEW_KIND);
    browser::bind_event(
        registry,
        REVIEW_KIND,
        "open",
        "Read the discussion and mark it as read",
        &["Enter"],
    );
    for (command, description, keys) in [
        (ReviewCommand::Reply.id(), "Draft a reply", &["r"][..]),
        (
            ReviewCommand::Jump.id(),
            "Go to the quoted lines",
            &["g", "f"][..],
        ),
    ] {
        register_action_command(
            registry,
            command,
            description,
            CommandScope::focused(&[REVIEW_KIND]),
        );
        for mode in ["normal", "select"] {
            registry.binding(REVIEW_KIND, mode, keys, command);
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "author", rename_all = "snake_case")]
enum Author {
    User,
    Agent { model: String, role: String },
}

#[derive(Serialize)]
struct Message {
    sequence: u64,
    #[serde(flatten)]
    author: Author,
    body: String,
}

struct Thread {
    quote: ReviewQuote,
    messages: Vec<Message>,
    read_through: u64,
}

impl Thread {
    fn unread(&self) -> bool {
        self.messages
            .iter()
            .rev()
            .take_while(|m| m.sequence > self.read_through)
            .any(|m| matches!(m.author, Author::Agent { .. }))
    }
}

/// Threads are append-only, so an ID always resolves to the same quote.
#[derive(Default)]
pub struct Review {
    threads: Vec<Thread>,
    revision: u64,
}

impl Review {
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub fn unread_count(&self) -> usize {
        self.threads.iter().filter(|thread| thread.unread()).count()
    }

    pub fn quote(&self, id: ThreadId) -> Result<&ReviewQuote> {
        Ok(&self.thread(id)?.quote)
    }

    pub fn publish(&mut self, drafts: Vec<ReviewDraft>) -> Result<Vec<ThreadId>> {
        ensure!(!drafts.is_empty(), "no review comments to publish");
        for draft in &drafts {
            self.validate(draft)?;
        }
        Ok(drafts
            .into_iter()
            .map(|draft| self.append(draft, Author::User))
            .collect())
    }

    fn thread(&self, id: ThreadId) -> Result<&Thread> {
        self.threads
            .get(id.0.get() - 1)
            .with_context(|| format!("unknown review thread {id}"))
    }

    fn validate(&self, draft: &ReviewDraft) -> Result<()> {
        draft.validate()?;
        if let ReviewDraftTarget::Reply(id) = draft.target {
            self.thread(id)?;
        }
        Ok(())
    }

    fn append(&mut self, draft: ReviewDraft, author: Author) -> ThreadId {
        let id = match draft.target {
            ReviewDraftTarget::New(quote) => {
                self.threads.push(Thread {
                    quote,
                    messages: Vec::new(),
                    read_through: 0,
                });
                thread_id(self.threads.len() - 1)
            }
            ReviewDraftTarget::Reply(id) => id,
        };
        self.revision += 1;
        self.threads[id.0.get() - 1].messages.push(Message {
            sequence: self.revision,
            author,
            body: draft.body,
        });
        id
    }

    fn read(&mut self, id: ThreadId, through: u64) -> Result<()> {
        ensure!(through <= self.revision, "invalid review revision");
        let thread = self
            .threads
            .get_mut(id.0.get() - 1)
            .with_context(|| format!("unknown review thread {id}"))?;
        if through > thread.read_through && thread.unread() {
            thread.read_through = through;
            self.revision += 1;
        }
        Ok(())
    }
}

fn thread_id(index: usize) -> ThreadId {
    ThreadId(NonZeroUsize::new(index + 1).expect("one-based thread numbers start at one"))
}
