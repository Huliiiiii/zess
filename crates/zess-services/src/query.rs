use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use zess_plugin::{FileSnapshot, QueryWatch, SearchCursor, SearchMatch};

use crate::DirectoryEntry;
use zess_git::{
    Commit, CommitFileList, DiffSide, DiffSource, DiffTarget, GitDecoration, GitDiff, GitEntry,
    GitWorktreeSnapshot,
};

#[derive(Clone, Debug, PartialEq)]
pub enum QueryRequest {
    ReadFile {
        path: std::path::PathBuf,
    },
    ReadComparisonFile {
        path: PathBuf,
    },
    List {
        path: String,
    },
    Preview {
        path: String,
        show_ignored: bool,
    },
    Search {
        pattern: String,
        start: Option<SearchCursor>,
    },
    Status {},
    StatusCounts {
        snapshot: std::sync::Arc<GitWorktreeSnapshot>,
    },
    GitDecorations {},
    Diff {
        path: String,
        original_path: Option<String>,
        side: Option<DiffSide>,
    },
    DiffFiles {
        source: DiffSource,
        files: Vec<DiffTarget>,
        render: Option<zess_git::DiffRenderOptions>,
    },
    Log {},
    CommitFiles {
        commit: String,
    },
    CommitDiff {
        commit: String,
        path: String,
        original_path: Option<String>,
    },
    Blob {
        commit: String,
        path: String,
    },
    IndexDocument {
        path: std::path::PathBuf,
    },
    StagedDocument {
        target: DiffTarget,
    },
}

impl QueryRequest {
    pub(crate) const fn is_comparison(&self) -> bool {
        matches!(
            self,
            Self::ReadComparisonFile { .. }
                | Self::IndexDocument { .. }
                | Self::StagedDocument { .. }
        )
    }

    /// Names the query in diagnostics. Subscriptions identify the source with `QueryWatch`.
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::ReadFile { .. } => "text.read-file",
            Self::ReadComparisonFile { .. } => "git.read-comparison-file",
            Self::List { .. } => "fs.list",
            Self::Preview { .. } => "fs.preview",
            Self::Search { .. } => "fs.search",
            Self::Status {} | Self::StatusCounts { .. } => "git.status",
            Self::GitDecorations {} => "git.decorations",
            Self::Diff { .. } => "git.diff",
            Self::DiffFiles { .. } => "git.diff-files",
            Self::Log {} => "git.log",
            Self::CommitFiles { .. } => "git.commit-files",
            Self::CommitDiff { .. } => "git.commit-diff",
            Self::Blob { .. } => "git.blob",
            Self::IndexDocument { .. } => "git.index-document",
            Self::StagedDocument { .. } => "git.staged-document",
        }
    }

    /// Identifies the source to observe for a native page's read.
    pub fn watch(&self) -> Option<QueryWatch> {
        Some(match self {
            Self::List { path } => QueryWatch::Directory { path: path.clone() },
            Self::Preview { path, .. } => QueryWatch::FilePreview { path: path.clone() },
            Self::Status {} => QueryWatch::GitStatus,
            Self::GitDecorations {} => QueryWatch::GitDecorations,
            Self::Log {} => QueryWatch::GitLog,
            Self::CommitFiles { commit } => QueryWatch::GitCommitFiles {
                commit: commit.clone(),
            },
            Self::DiffFiles { source, files, .. } => QueryWatch::GitDiffFiles {
                source: source.clone(),
                files: files.clone(),
            },
            _ => return None,
        })
    }
}

#[derive(Debug)]
pub enum FileRead {
    Missing {
        error: anyhow::Error,
    },
    Present {
        target: std::path::PathBuf,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub enum ComparisonFile {
    Missing,
    Binary,
    Text(helix_core::Rope),
}

#[derive(Clone, Debug)]
pub enum IndexDocument {
    Present(zess_git::ComparisonContent<zess_git::IndexSnapshot>),
    Deleted(zess_git::ComparisonContent<zess_git::IndexSnapshot>),
}

fn serialize_status_entries<S: serde::Serializer>(
    snapshot: &GitWorktreeSnapshot,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct StatusEntries<'a> {
        entries: &'a [GitEntry],
        #[serde(skip_serializing_if = "Option::is_none")]
        path_warning: Option<&'a str>,
    }

    StatusEntries {
        entries: &snapshot.entries,
        path_warning: snapshot.path_warning.as_deref(),
    }
    .serialize(serializer)
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueryResult {
    Directory {
        path: String,
        entries: Vec<DirectoryEntry>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path_warning: Option<String>,
    },
    Text {
        path: String,
        text: String,
        truncated: bool,
    },
    #[serde(skip)]
    FileRead {
        file: FileRead,
    },
    #[serde(skip)]
    ComparisonFile(ComparisonFile),
    Search {
        matches: Vec<SearchMatch>,
        next: Option<SearchCursor>,
    },
    Diff {
        path: String,
        text: String,
    },
    GitDiff {
        diff: GitDiff,
    },
    Status {
        #[serde(flatten, serialize_with = "serialize_status_entries")]
        snapshot: GitWorktreeSnapshot,
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "zess_error::serialize_optional_error_message"
        )]
        line_count_error: Option<anyhow::Error>,
    },
    GitDecorations {
        entries: Vec<GitDecoration>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path_warning: Option<String>,
    },
    Log {
        commits: Vec<Commit>,
    },
    CommitFiles(CommitFileList),
    Snapshot {
        snapshot: FileSnapshot,
    },
    #[serde(skip)]
    IndexDocument(IndexDocument),
    #[serde(skip)]
    StagedDocument(zess_git::ComparisonContent<zess_git::StagedDiff>),
    Unsupported {
        message: String,
    },
}

impl QueryResult {
    pub(crate) fn into_value(self, handle: u64) -> Result<Value> {
        let mut value = serde_json::to_value(self)?;
        value["handle"] = handle.into();
        Ok(value)
    }
}

pub enum QueryPoll {
    Pending,
    Ready(Result<QueryResult>),
}

impl QueryPoll {
    pub(crate) fn into_value(self, handle: u64) -> Value {
        match self {
            Self::Pending => json!({"status":"pending"}),
            Self::Ready(result) => {
                let result = match result.and_then(|result| result.into_value(handle)) {
                    Ok(value) => value,
                    Err(error) => json!({"error": format!("{error:#}")}),
                };
                json!({"status": "ready", "result": result})
            }
        }
    }
}
