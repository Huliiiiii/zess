use std::{
    fmt,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexRepresentation {
    #[default]
    Blob,
    /// Index content after applying Git's worktree filters.
    Worktree,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewSource {
    Document {
        path: PathBuf,
    },
    Worktree {
        path: PathBuf,
    },
    Index {
        path: PathBuf,
        #[serde(default)]
        representation: IndexRepresentation,
    },
    Head {
        path: PathBuf,
    },
    Commit {
        path: PathBuf,
        commit: String,
    },
}

impl ReviewSource {
    pub fn path(&self) -> &Path {
        match self {
            Self::Document { path }
            | Self::Worktree { path }
            | Self::Index { path, .. }
            | Self::Head { path }
            | Self::Commit { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewQuote {
    pub source: ReviewSource,
    /// One-based line numbers, including both endpoints.
    pub start_line: usize,
    pub end_line: usize,
    pub code: String,
}

impl ReviewQuote {
    pub const MAX_BYTES: usize = 64 * 1024;
    pub const MAX_LINES: usize = 1000;

    pub fn validate(&self) -> Result<()> {
        let path = self.source.path();
        let raw = path.to_str().context("review paths must be UTF-8")?;
        ensure!(
            !raw.trim().is_empty()
                && raw.len() <= 4096
                && !raw
                    .strip_suffix('.')
                    .unwrap_or(raw)
                    .ends_with(std::path::is_separator)
                && !raw.chars().any(char::is_control)
                && !raw.starts_with('\\')
                && !matches!(raw.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..])
                && !raw.split(['/', '\\']).any(|part| part == "..")
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "expected a workspace-relative file path"
        );
        if let ReviewSource::Commit { commit, .. } = &self.source {
            ensure!(
                matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected a full Git commit ID"
            );
        }
        ensure!(
            self.start_line > 0 && self.start_line <= self.end_line,
            "expected a one-based inclusive line range"
        );
        ensure!(
            !self.code.is_empty()
                && self.code.len() <= Self::MAX_BYTES
                && !self.code.contains('\0'),
            "expected a nonempty text excerpt of at most 64 KiB"
        );
        let lines = self.end_line - self.start_line + 1;
        ensure!(
            lines <= Self::MAX_LINES && self.code.lines().count() == lines,
            "excerpt must match the quoted range of at most 1000 lines"
        );
        Ok(())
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
