use std::{fmt, num::NonZeroUsize, str::FromStr};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub use crate::{
    IndexRepresentation, SelectedLines as ReviewQuote, SourceRevision as ReviewSource,
};

pub const REVIEW_KIND: &str = "review";

#[derive(Clone, Copy)]
pub enum ReviewCommand {
    Comment,
    Reply,
    Jump,
    Send,
}

impl ReviewCommand {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Reply => "review.reply",
            Self::Jump => "review.jump",
            Self::Send => "review-send",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Comment, Self::Reply, Self::Jump, Self::Send]
            .into_iter()
            .find(|command| command.id() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(pub NonZeroUsize);

impl fmt::Display for ThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "C{}", self.0)
    }
}

impl FromStr for ThreadId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let number = value
            .strip_prefix('C')
            .context("expected a thread ID such as C3")?;
        ensure!(
            matches!(number.as_bytes(), [b'1'..=b'9', ..]),
            "invalid review thread ID"
        );
        Ok(Self(number.parse().context("invalid review thread ID")?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewDraftTarget {
    New(ReviewQuote),
    Reply(ThreadId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDraft {
    pub target: ReviewDraftTarget,
    pub body: String,
}

impl ReviewDraft {
    pub fn validate(&self) -> Result<()> {
        if let ReviewDraftTarget::New(quote) = &self.target {
            quote.validate()?;
        }
        ensure!(
            !self.body.trim().is_empty()
                && self.body.len() <= 64 * 1024
                && !self.body.contains('\0'),
            "expected a nonempty comment of at most 64 KiB"
        );
        Ok(())
    }
}
