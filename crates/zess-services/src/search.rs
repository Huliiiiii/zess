use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind};
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use zess_filter::compile_smart_regex;
use zess_platform::{WalkExcludes, WalkOptions};
use zess_plugin::{
    RESULT_PAGE_BYTES, RESULT_PAGE_FILES, RESULT_PAGE_RANGES, SearchCursor, SearchMatch,
};

use crate::jobs::Cancellation;
use crate::query::QueryResult;
use crate::workspace::Workspace;

const SNIPPET_LIMIT: usize = 512;

impl Workspace {
    pub(crate) fn search(
        &self,
        pattern: &str,
        start: Option<&SearchCursor>,
        cancellation: &Cancellation,
    ) -> Result<QueryResult> {
        self.search_documents(pattern, start, cancellation, &HashMap::new())
    }

    pub(crate) fn search_documents(
        &self,
        pattern: &str,
        start: Option<&SearchCursor>,
        cancellation: &Cancellation,
        live: &HashMap<PathBuf, crate::LiveDocument>,
    ) -> Result<QueryResult> {
        let regex = compile_smart_regex(pattern)?;
        let mut matches = Vec::new();
        let mut next = None;
        if pattern.is_empty() {
            return Ok(QueryResult::Search { matches, next });
        }

        cancellation.check()?;
        let start = start.map(|cursor| (self.root.join(&cursor.path), cursor));
        let paths = self.search_paths(start.as_ref().map(|(path, _)| path.as_path()))?;
        cancellation.check()?;

        let mut remaining = RESULT_PAGE_RANGES;
        let mut documents = 0;
        let mut page_bytes = 0;
        let mut bytes = Vec::new();
        for path in paths {
            cancellation.check()?;
            let Ok(relative) = path.strip_prefix(&self.root) else {
                continue;
            };
            let Some(relative_text) = relative.to_str() else {
                continue;
            };
            let mut snapshot;
            let mut disk;
            let reader: &mut dyn BufRead = if let Some(document) = live.get(&path) {
                snapshot = std::io::Cursor::new(document.rope.to_string());
                &mut snapshot
            } else if let Some(reader) = self.search_reader(&path, relative_text)? {
                disk = reader;
                &mut disk
            } else {
                continue;
            };
            let (first_line, first_column) = start
                .as_ref()
                .filter(|(start, _)| *start == path)
                .map_or((0, 0), |(_, cursor)| {
                    (cursor.line, cursor.column.unwrap_or(0))
                });
            let previous = matches.len();
            let previous_remaining = remaining;
            let file_bytes = scan_text_file(reader, &mut bytes, cancellation, |line, text| {
                if line >= first_line && next.is_none() {
                    let mut ranges = Vec::new();
                    let offsets = regex.find_iter(text).map(|found| found.range());
                    for range in character_ranges(text, offsets) {
                        cancellation.check()?;
                        if line == first_line && range.start < first_column {
                            continue;
                        }
                        if remaining == 0 {
                            next = Some(SearchCursor {
                                path: relative_text.to_owned(),
                                line,
                                column: if ranges.is_empty() {
                                    None
                                } else {
                                    Some(range.start)
                                },
                            });
                            break;
                        }
                        ranges.push(range);
                        remaining -= 1;
                    }
                    if !ranges.is_empty() {
                        matches.push(SearchMatch {
                            path: zess_platform::slash_separated_path(relative_text),
                            line,
                            ranges,
                            text: snippet(text),
                        });
                    }
                }
                Ok(())
            })
            .with_context(|| format!("read {relative_text}"))?;
            let Some(file_bytes) = file_bytes else {
                matches.truncate(previous);
                remaining = previous_remaining;
                next = None;
                continue;
            };

            if let Some(first) = matches.get(previous) {
                // Only validated matching files consume the document budget. A single
                // oversized file gets its own page so every cursor can advance.
                if documents == RESULT_PAGE_FILES
                    || (documents > 0 && page_bytes + file_bytes > RESULT_PAGE_BYTES)
                {
                    next = Some(SearchCursor {
                        path: relative_text.to_owned(),
                        line: first.line,
                        column: None,
                    });
                    matches.truncate(previous);
                    break;
                }
                documents += 1;
                page_bytes += file_bytes;
            }
            if next.is_some() {
                break;
            }
        }
        Ok(QueryResult::Search { matches, next })
    }

    fn search_paths(&self, start: Option<&Path>) -> Result<Vec<PathBuf>> {
        let ignores = self.git_queries.ignore_files(&self.root);
        let mut paths = self.filesystem.walk_directory(
            &self.root,
            WalkOptions {
                max_depth: None,
                hidden: true,
                ignore: true,
                require_git: false,
                excludes: Some(WalkExcludes {
                    root: ignores.worktree,
                    global: ignores.global,
                    local: ignores.local,
                }),
            },
        )?;
        if let Some(path) = start {
            paths.retain(|candidate| candidate.as_path() >= path);
        }
        paths.sort_unstable();
        Ok(paths)
    }

    fn search_reader(&self, path: &Path, relative_text: &str) -> Result<Option<impl BufRead>> {
        match self.filesystem.symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {relative_text}"));
            }
        }
        let file = match self.filesystem.open_read(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("open {relative_text}")),
        };
        let mut reader = BufReader::new(file);
        if reader
            .fill_buf()
            .with_context(|| format!("read {relative_text}"))?
            .contains(&0)
        {
            return Ok(None);
        }
        Ok(Some(reader))
    }
}

// Validate through EOF even after reaching the page limit. A later NUL or
// invalid UTF-8 sequence invalidates all earlier matches and the cursor.
fn scan_text_file(
    mut reader: impl BufRead,
    bytes: &mut Vec<u8>,
    cancellation: &Cancellation,
    mut visit: impl FnMut(usize, &str) -> Result<()>,
) -> Result<Option<usize>> {
    let mut file_bytes = 0;
    let mut line = 0;
    loop {
        cancellation.check()?;
        bytes.clear();
        let read = reader.read_until(b'\n', bytes)?;
        if read == 0 {
            return Ok(Some(file_bytes));
        }
        file_bytes += read;
        let Some(text) = std::str::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0'))
        else {
            return Ok(None);
        };
        let text = text
            .strip_suffix('\n')
            .map_or(text, |line| line.strip_suffix('\r').unwrap_or(line));
        visit(line, text)?;
        line += 1;
    }
}

pub(crate) fn character_ranges(
    text: &str,
    offsets: impl Iterator<Item = Range<usize>>,
) -> impl Iterator<Item = Range<usize>> {
    let mut byte = 0;
    let mut column = 0;
    offsets.map(move |range| {
        let start = column + text[byte..range.start].chars().count();
        byte = range.end;
        column = start + text[range].chars().count();
        start..column
    })
}

fn snippet(text: &str) -> String {
    let mut chars = text.chars();
    let mut snippet: String = chars
        .by_ref()
        .take(SNIPPET_LIMIT)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if chars.next().is_some() {
        snippet.push('…');
    }
    snippet
}
