use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use zess_plugin::review::{ReviewDraft, ReviewDraftTarget, ReviewQuote, ReviewSource, ThreadId};

use super::{Author, Review, thread_id};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    source: ReviewSource,
    start_line: usize,
    end_line: usize,
    code: String,
    body: String,
    model: String,
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    body: String,
    model: String,
    role: String,
}

impl Review {
    pub(super) fn call(&mut self, args: &[String], input: Option<&str>) -> Result<Value> {
        match (args, input) {
            ([cmd], Some(input)) if cmd == "add" => {
                let Add {
                    source,
                    start_line,
                    end_line,
                    code,
                    body,
                    model,
                    role,
                } = serde_json::from_str(input)?;
                let quote = ReviewQuote {
                    source,
                    start_line,
                    end_line,
                    code,
                };
                self.post(ReviewDraftTarget::New(quote), Reply { body, model, role })
            }
            ([cmd, id], Some(input)) if cmd == "reply" => self.post(
                ReviewDraftTarget::Reply(id.parse()?),
                serde_json::from_str(input)?,
            ),
            ([cmd, rest @ ..], None) if cmd == "list" => self.list(offset(rest)?),
            ([cmd, id, rest @ ..], None) if cmd == "show" => self.show(id.parse()?, offset(rest)?),
            _ => bail!(
                "expected review list [offset], show C3 [offset], add or reply C3. Only add and reply require JSON on stdin"
            ),
        }
    }

    fn post(&mut self, target: ReviewDraftTarget, reply: Reply) -> Result<Value> {
        let Reply { body, model, role } = reply;
        for (field, value) in [("model", &model), ("role", &role)] {
            ensure!(
                !value.trim().is_empty()
                    && value.len() <= 256
                    && !value.chars().any(char::is_control),
                "expected a nonempty single-line {field} of at most 256 bytes"
            );
        }
        let draft = ReviewDraft { target, body };
        self.validate(&draft)?;
        let id = self.append(draft, Author::Agent { model, role });
        Ok(json!({ "id": id.to_string(), "sequence": self.revision }))
    }

    fn list(&self, start: usize) -> Result<Value> {
        let remaining = self.threads.get(start..).context("invalid thread offset")?;
        // Even 32 fully escaped 4 KiB paths fit the management response.
        let threads = remaining
            .iter()
            .take(32)
            .enumerate()
            .map(|(index, thread)| {
                json!({
                    "id": thread_id(start + index).to_string(),
                    "source": thread.quote.source,
                    "start_line": thread.quote.start_line,
                    "end_line": thread.quote.end_line,
                    "messages": thread.messages.len(),
                    "unread": thread.unread(),
                })
            })
            .collect::<Vec<_>>();
        let next = start + threads.len();
        Ok(json!({ "threads": threads, "next": (next < self.threads.len()).then_some(next) }))
    }

    fn show(&self, id: ThreadId, start: usize) -> Result<Value> {
        let thread = self.thread(id)?;
        let remaining = thread
            .messages
            .get(start..)
            .context("invalid message offset")?;
        // Reserve space for the quote and the transport envelope. A single
        // 64 KiB body fits here even if every byte needs a JSON Unicode escape.
        let messages = {
            let mut budget = 512 * 1024;
            let mut messages = Vec::new();
            for message in remaining {
                let size = serde_json::to_vec(message)?.len() + 1;
                if size > budget {
                    break;
                }
                budget -= size;
                messages.push(message);
            }
            messages
        };
        let next = start + messages.len();
        Ok(json!({
            "id": id.to_string(),
            "quote": thread.quote,
            "messages": messages,
            "next": (next < thread.messages.len()).then_some(next),
        }))
    }
}

fn offset(args: &[String]) -> Result<usize> {
    match args {
        [] => Ok(0),
        [value] => Ok(value.parse().context("expected a nonnegative offset")?),
        _ => bail!("expected a single optional offset"),
    }
}
