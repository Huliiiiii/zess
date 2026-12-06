use std::io::{BufRead, BufReader, ErrorKind};

use anyhow::{Context, Result};
use zess_filter::Filter;
use zess_platform::{WalkExcludes, WalkOptions};

use crate::jobs::Cancellation;
use zess_plugin::{SearchCursor, SearchMatch};

use crate::query::QueryResult;
use crate::workspace::Workspace;

const PAGE_SIZE: usize = 1000;
const SNIPPET_LIMIT: usize = 512;

impl Workspace {
    #[expect(
        clippy::too_many_lines,
        reason = "The scan validates each file through EOF so invalid UTF-8 or a NUL later in the file can invalidate earlier matches and the pagination cursor."
    )]
    pub(crate) fn search(
        &self,
        pattern: &str,
        start: Option<&SearchCursor>,
        cancellation: &Cancellation,
    ) -> Result<QueryResult> {
        let filter = Filter::compile_smart_regex(pattern)?;
        let mut matches = Vec::new();
        let mut next = None;
        if filter.is_empty() {
            return Ok(QueryResult::Search { matches, next });
        }

        cancellation.check()?;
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
        cancellation.check()?;
        let start = start.map(|cursor| (self.root.join(&cursor.path), cursor.line));
        if let Some((path, _)) = &start {
            paths.retain(|candidate| candidate >= path);
        }
        paths.sort_unstable();

        let mut bytes = Vec::new();
        'paths: for path in paths {
            cancellation.check()?;
            let Some(relative) = path.strip_prefix(&self.root).ok() else {
                continue;
            };
            let Some(relative_text) = relative.to_str() else {
                continue;
            };
            match self.filesystem.symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {relative_text}"));
                }
            }
            let file = match self.filesystem.open_read(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error).with_context(|| format!("open {relative_text}")),
            };
            let mut reader = BufReader::new(file);
            if reader
                .fill_buf()
                .with_context(|| format!("read {relative_text}"))?
                .contains(&0)
            {
                continue;
            }
            let first_line = start
                .as_ref()
                .filter(|(start, _)| *start == path)
                .map_or(0, |(_, line)| *line);
            let mut line = 0;
            let previous = matches.len();
            loop {
                cancellation.check()?;
                bytes.clear();
                let read = reader
                    .read_until(b'\n', &mut bytes)
                    .with_context(|| format!("read {relative_text}"))?;
                if read == 0 {
                    break;
                }
                let Some(text) = std::str::from_utf8(&bytes)
                    .ok()
                    .filter(|text| !text.contains('\0'))
                else {
                    matches.truncate(previous);
                    next = None;
                    continue 'paths;
                };
                let text = text
                    .strip_suffix('\n')
                    .map_or(text, |line| line.strip_suffix('\r').unwrap_or(line));
                if line >= first_line && next.is_none() && filter.is_match(text) {
                    if matches.len() == PAGE_SIZE {
                        next = Some(SearchCursor {
                            path: relative_text.to_owned(),
                            line,
                        });
                    } else {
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
                        matches.push(SearchMatch {
                            path: zess_platform::slash_separated_path(relative_text),
                            line,
                            text: snippet,
                        });
                    }
                }
                line += 1;
            }
            if next.is_some() {
                break;
            }
        }
        Ok(QueryResult::Search { matches, next })
    }
}
