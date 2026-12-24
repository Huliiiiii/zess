use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use zess_git::{DiffRenderOptions, DiffSource, DiffTarget};
use zess_plugin::SearchCursor;

use crate::{QueryKey, QueryRequest, string};

#[derive(Deserialize)]
struct Empty {}

#[derive(Deserialize)]
struct Search {
    pattern: String,
    #[serde(default)]
    start: Option<SearchCursor>,
}

#[derive(Deserialize)]
struct DiffFiles {
    source: DiffSource,
    files: Vec<DiffTarget>,
    #[serde(default)]
    render: DiffRenderOptions,
}

#[derive(Deserialize)]
struct Commit {
    commit: String,
}

#[derive(Deserialize)]
struct CommitDiff {
    commit: String,
    path: String,
    original_path: Option<String>,
}

#[derive(Deserialize)]
struct Blob {
    commit: String,
    path: String,
}

fn list_path(args: &Value) -> &str {
    args["path"].as_str().unwrap_or("")
}

fn diff_paths(args: &Value) -> Result<(&str, Option<&str>)> {
    Ok((string(args, "path")?, args["original_path"].as_str()))
}

pub(super) fn read(operation: &str, args: &Value) -> Result<QueryRequest> {
    Ok(match operation {
        "fs.list" => QueryRequest::List {
            path: list_path(args).into(),
        },
        "fs.preview" => QueryRequest::Preview {
            path: string(args, "path")?.into(),
            show_ignored: args["show_ignored"].as_bool().unwrap_or(false),
        },
        "fs.search" => {
            let Search { pattern, start } = Search::deserialize(args)?;
            QueryRequest::Search { pattern, start }
        }
        "git.status" => QueryRequest::Status {},
        "git.decorations" => QueryRequest::GitDecorations {},
        "git.diff" => {
            let (path, original_path) = diff_paths(args)?;
            QueryRequest::Diff {
                path: path.into(),
                original_path: original_path.map(str::to_owned),
                side: Option::deserialize(&args["side"])?,
            }
        }
        "git.diff-files" => {
            let DiffFiles {
                source,
                files,
                render,
            } = DiffFiles::deserialize(args)?;
            QueryRequest::DiffFiles {
                source,
                files,
                render: Some(render),
            }
        }
        "git.log" => {
            Empty::deserialize(args)?;
            QueryRequest::Log {}
        }
        "git.commit-files" => {
            let Commit { commit } = Commit::deserialize(args)?;
            QueryRequest::CommitFiles { commit }
        }
        "git.commit-diff" => {
            let CommitDiff {
                commit,
                path,
                original_path,
            } = CommitDiff::deserialize(args)?;
            QueryRequest::CommitDiff {
                commit,
                path,
                original_path,
            }
        }
        "git.blob" => {
            let Blob { commit, path } = Blob::deserialize(args)?;
            QueryRequest::Blob { commit, path }
        }
        "text.read-file" => bail!("file reads require the native editor API"),
        "git.index-document" | "git.staged-document" | "git.read-comparison-file" => {
            bail!("Git document comparisons require the native editor API")
        }
        _ => bail!("unknown query operation: {operation}"),
    })
}

pub(super) fn watch(operation: &str, args: &Value) -> Result<QueryKey> {
    match operation {
        "fs.list" => QueryKey::filesystem(list_path(args)),
        "fs.preview" => QueryKey::filesystem(string(args, "path")?),
        "git.status" => Ok(QueryKey::GitStatus),
        "git.decorations" => Ok(QueryKey::GitDecorations),
        "git.log" => Ok(QueryKey::GitLog),
        "git.commit-files" => Ok(QueryKey::GitCommitFiles {
            commit: string(args, "commit")?.into(),
            path: args["path"].as_str().map(str::to_owned),
        }),
        "git.blob" => Ok(QueryKey::GitBlob {
            commit: string(args, "commit")?.into(),
            path: args["path"].as_str().map(str::to_owned),
        }),
        "git.commit-diff" => {
            let commit = string(args, "commit")?;
            let (path, original_path) = diff_paths(args)?;
            Ok(QueryKey::GitCommitDiff {
                commit: commit.into(),
                path: path.into(),
                original_path: original_path.map(str::to_owned),
            })
        }
        "git.diff" => {
            let (path, original) = diff_paths(args)?;
            QueryKey::diff(path, original)
        }
        "git.diff-files" => {
            let DiffFiles { source, files, .. } = DiffFiles::deserialize(args)?;
            QueryKey::diff_files(&source, &files)
        }
        _ => bail!("operation cannot be observed: {operation}"),
    }
}
