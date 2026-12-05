use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use crate::query::{QueryRequest, QueryResult};
use anyhow::{Context, Result, bail};
use zess_platform::{WalkExcludes, WalkOptions};

use crate::jobs::Cancellation;
use crate::workspace::Workspace;

const PREVIEW_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DirectoryEntry {
    pub path: String,
    pub name: String,
    pub kind: DirectoryEntryKind,
    pub size: u64,
    pub ignored: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DirectoryEntryKind {
    Directory,
    Symlink,
    File,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileOperation {
    Create {
        path: String,
        #[serde(default)]
        directory: bool,
    },
    Rename {
        path: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<bool>,
    },
    Delete {
        path: String,
        #[serde(default)]
        directory: bool,
    },
}

impl FileOperation {
    pub(crate) const fn expected_directory(&self) -> Option<bool> {
        match self {
            Self::Create { .. } => None,
            Self::Rename { directory, .. } => *directory,
            Self::Delete { directory, .. } => Some(*directory),
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::Create { path, .. } | Self::Rename { path, .. } | Self::Delete { path, .. } => {
                path
            }
        }
    }
}

pub struct AppliedOperations {
    pub applied: Vec<FileOperation>,
    pub remaining: Vec<FileOperation>,
    pub error: Option<anyhow::Error>,
}

#[derive(Clone, Copy)]
pub(crate) enum Request {
    List,
    Preview { show_ignored: bool },
}

impl Request {
    pub(crate) fn from_query(query: &QueryRequest) -> Result<(&str, Self)> {
        match query {
            QueryRequest::List { path } => Ok((path, Self::List)),
            QueryRequest::Preview { path, show_ignored } => Ok((
                path,
                Self::Preview {
                    show_ignored: *show_ignored,
                },
            )),
            _ => bail!("not a filesystem query"),
        }
    }
}

pub(crate) struct Entry {
    name: String,
    kind: DirectoryEntryKind,
    size: u64,
    ignored: bool,
}

pub(crate) enum Snapshot {
    Directory {
        entries: Vec<Entry>,
        path_warning: Option<String>,
    },
    Text {
        text: String,
        truncated: bool,
    },
    Unsupported(&'static str),
}

impl Snapshot {
    pub(crate) fn response(&self, relative: &str, request: Request) -> Result<QueryResult> {
        let directory_path = relative.ends_with(['/', std::path::MAIN_SEPARATOR])
            || relative
                .strip_suffix('.')
                .is_some_and(|parent| parent.ends_with(['/', std::path::MAIN_SEPARATOR]));
        if directory_path && !matches!(self, Self::Directory { .. }) {
            bail!("not a directory: {relative}");
        }
        if matches!(request, Request::List) && !matches!(self, Self::Directory { .. }) {
            bail!("cannot list a file: {relative}");
        }

        Ok(match self {
            Self::Directory {
                entries,
                path_warning,
            } => {
                let entry_parent = zess_platform::slash_separated_path(relative);
                let entries = entries
                    .iter()
                    .filter(|entry| match request {
                        Request::List => true,
                        Request::Preview { show_ignored } => show_ignored || !entry.ignored,
                    })
                    .map(|entry| DirectoryEntry {
                        path: if entry_parent.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{}/{}", entry_parent.trim_end_matches('/'), entry.name)
                        },
                        name: entry.name.clone(),
                        kind: entry.kind,
                        size: entry.size,
                        ignored: entry.ignored,
                    })
                    .collect();
                QueryResult::Directory {
                    path: relative.into(),
                    entries,
                    path_warning: path_warning.clone(),
                }
            }
            Self::Text { text, truncated } => QueryResult::Text {
                path: relative.into(),
                text: text.clone(),
                truncated: *truncated,
            },
            Self::Unsupported(message) => QueryResult::Unsupported {
                message: (*message).into(),
            },
        })
    }
}

fn has_svg_root(text: &str) -> Option<()> {
    let mut text = text.strip_prefix('\u{feff}').unwrap_or(text);
    loop {
        text = text.trim_start_matches([' ', '\t', '\r', '\n']);
        let (_, rest) = if let Some(instruction) = text.strip_prefix("<?") {
            instruction.split_once("?>")?
        } else if let Some(comment) = text.strip_prefix("<!--") {
            comment.split_once("-->")?
        } else if let Some(doctype) = text.strip_prefix("<!DOCTYPE ") {
            let (declaration, rest) = doctype.split_once('>')?;
            if declaration.contains('[') {
                rest.split_once("]>")?
            } else {
                (declaration, rest)
            }
        } else {
            break;
        };
        text = rest;
    }

    let root = text.strip_prefix("<svg")?;
    match root.as_bytes().first()? {
        b'>' => Some(()),
        b'/' if root.starts_with("/>") => Some(()),
        b' ' | b'\t' | b'\r' | b'\n' if root.contains('>') => Some(()),
        _ => None,
    }
}

fn has_raster_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(b"BM") && bytes.get(6..10) == Some(b"\0\0\0\0")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
        || bytes.starts_with(b"II+\0")
        || bytes.starts_with(b"MM\0+")
        || bytes.starts_with(b"\0\0\x01\0")
        || bytes.starts_with(b"RIFF") && bytes.get(8..14) == Some(b"WEBPVP")
        || matches!(
            bytes.get(4..12),
            Some(
                b"ftypavif"
                    | b"ftypavis"
                    | b"ftypheic"
                    | b"ftypheix"
                    | b"ftyphevc"
                    | b"ftyphevx"
                    | b"ftypmif1"
                    | b"ftypmsf1"
            )
        )
}

pub(crate) fn preview_file_text<'a>(
    path: &str,
    bytes: &'a [u8],
    truncated: bool,
) -> Result<&'a str, &'static str> {
    const IMAGE_PREVIEW_UNSUPPORTED: &str = "Image preview is not implemented";

    let text = if bytes.contains(&0) {
        None
    } else {
        match std::str::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) if truncated && error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()
            }
            Err(_) => None,
        }
    };

    if let Some(text) = text {
        let svg_extension = Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"));
        if svg_extension && has_svg_root(text).is_some() {
            return Err(IMAGE_PREVIEW_UNSUPPORTED);
        }
        return Ok(text);
    }

    if has_raster_signature(bytes) {
        Err(IMAGE_PREVIEW_UNSUPPORTED)
    } else {
        Err("Binary preview is not implemented")
    }
}

impl Workspace {
    pub(crate) fn read_fs(&self, relative: &str, cancellation: &Cancellation) -> Result<Snapshot> {
        let snapshot = self.read_fs_inner(relative, cancellation)?;
        cancellation.check()?;
        #[cfg(test)]
        if let Some(hook) = &self.read_hook {
            hook(relative);
        }
        Ok(snapshot)
    }

    fn read_fs_inner(&self, relative: &str, cancellation: &Cancellation) -> Result<Snapshot> {
        let path = self.path(relative)?;
        let metadata = self
            .filesystem
            .metadata(&path)
            .with_context(|| format!("cannot inspect preview path {}", path.display()))?;

        if metadata.is_dir() {
            return self.read_directory(relative, cancellation);
        }

        let mut file = self
            .filesystem
            .open_read(&path)
            .with_context(|| format!("cannot open preview file {}", path.display()))?;
        let mut bytes = Vec::with_capacity(
            usize::try_from(metadata.len())
                .unwrap_or(usize::MAX)
                .min(PREVIEW_LIMIT),
        );
        let mut chunk = [0; 16 * 1024];

        while bytes.len() < PREVIEW_LIMIT {
            cancellation.check()?;

            let limit = chunk.len().min(PREVIEW_LIMIT - bytes.len());
            let read = file
                .read(&mut chunk[..limit])
                .with_context(|| format!("cannot read preview file {}", path.display()))?;

            if read == 0 {
                break;
            }

            bytes.extend_from_slice(&chunk[..read]);
        }

        cancellation.check()?;

        let truncated = metadata.len() > bytes.len() as u64;

        Ok(match preview_file_text(relative, &bytes, truncated) {
            Ok(text) => Snapshot::Text {
                text: text.to_owned(),
                truncated,
            },
            Err(message) => Snapshot::Unsupported(message),
        })
    }

    fn read_directory(&self, relative: &str, cancellation: &Cancellation) -> Result<Snapshot> {
        let path = self.path(relative)?;
        let path = self
            .filesystem
            .canonicalize(&path)
            .with_context(|| format!("cannot resolve directory {}", path.display()))?;
        let mut visible = HashSet::new();

        cancellation.check()?;
        let ignores = self.git_queries.ignore_files(&path);

        for path in self
            .filesystem
            .walk_directory(
                &path,
                WalkOptions {
                    max_depth: Some(1),
                    hidden: false,
                    ignore: false,
                    require_git: false,
                    excludes: Some(WalkExcludes {
                        root: ignores.worktree,
                        global: ignores.global,
                        local: ignores.local,
                    }),
                },
            )
            .with_context(|| format!("cannot read ignore rules for {}", path.display()))?
        {
            cancellation.check()?;
            visible.insert(path);
        }

        let mut entries = Vec::new();
        let mut skipped = 0;

        cancellation.check()?;

        for entry in self
            .filesystem
            .read_dir(&path)
            .with_context(|| format!("cannot list directory {}", path.display()))?
        {
            cancellation.check()?;

            let Ok(name) = entry.file_name().into_string() else {
                skipped += 1;
                continue;
            };
            let entry_path = entry.path();
            let metadata = self
                .filesystem
                .symlink_metadata(&entry_path)
                .with_context(|| {
                    format!("cannot inspect directory entry {}", entry_path.display())
                })?;
            let kind = if metadata.is_dir() {
                DirectoryEntryKind::Directory
            } else if metadata.is_symlink() {
                DirectoryEntryKind::Symlink
            } else {
                DirectoryEntryKind::File
            };
            entries.push(Entry {
                name,
                kind,
                size: metadata.len(),
                ignored: !visible.contains(&entry_path),
            });
        }

        cancellation.check()?;

        entries.sort_by(|a, b| {
            (b.kind == DirectoryEntryKind::Directory)
                .cmp(&(a.kind == DirectoryEntryKind::Directory))
                .then_with(|| zess_plugin::compare_file_paths(&a.name, &b.name))
        });

        cancellation.check()?;

        let path_warning = match skipped {
            0 => None,
            1 => Some("Skipped 1 directory entry with a non-UTF-8 name".into()),
            _ => Some(format!(
                "Skipped {skipped} directory entries with non-UTF-8 names"
            )),
        };
        Ok(Snapshot::Directory {
            entries,
            path_warning,
        })
    }
}
