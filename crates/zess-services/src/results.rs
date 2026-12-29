use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::mpsc::TryRecvError,
};

use anyhow::{Context, Result, bail, ensure};
use helix_core::Rope;
use zess_plugin::{
    BufferId, RESULT_PAGE_BYTES, RESULT_PAGE_FILES, RESULT_PAGE_RANGES, ReferenceLocation,
    ResultCursor, ResultLocations, SearchCursor,
};

use crate::{Cancellation, Job, JobScheduler, NativeServices, QueryResult, Workspace};

pub struct LiveDocument {
    pub buffer_id: BufferId,
    pub version: u64,
    pub rope: Rope,
}

pub enum ResultSource {
    Live { buffer_id: BufferId, version: u64 },
    File(Rope),
}

pub struct ResolvedDocument {
    pub path: PathBuf,
    pub source: ResultSource,
    pub ranges: Vec<Range<usize>>,
}

pub struct ResolvedPage {
    pub documents: Vec<ResolvedDocument>,
    pub next: Option<ResultCursor>,
}

pub struct ResultDocumentTask(Job<Result<ResolvedPage>>);

impl ResultDocumentTask {
    pub fn poll(&self) -> Option<Result<ResolvedPage>> {
        match self.0.result.try_recv() {
            Ok(page) => Some(page),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("result document worker stopped")))
            }
        }
    }
}

impl Drop for ResultDocumentTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl NativeServices {
    pub fn start_result_documents(
        &mut self,
        locations: ResultLocations,
        live: HashMap<PathBuf, LiveDocument>,
        reference_range: fn(&Rope, &ReferenceLocation) -> Option<Range<usize>>,
    ) -> Result<ResultDocumentTask> {
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let task = self
            .scheduler
            .as_ref()
            .unwrap()
            .start_task(move |workspace, cancellation| {
                let mut page = PageLoader {
                    workspace,
                    cancellation,
                    live,
                    documents: Vec::new(),
                    bytes: 0,
                };
                let next = match locations {
                    ResultLocations::Search { pattern, start } => {
                        Some(page.search(&pattern, start.as_ref())?)
                    }
                    ResultLocations::References(locations) => {
                        page.references(&locations, reference_range)?
                    }
                };
                Ok(ResolvedPage {
                    documents: page.documents,
                    next,
                })
            })?
            .context("background workers are busy")?;
        Ok(ResultDocumentTask(task))
    }
}

struct PageLoader<'a> {
    workspace: &'a Workspace,
    cancellation: &'a Cancellation,
    live: HashMap<PathBuf, LiveDocument>,
    documents: Vec<ResolvedDocument>,
    bytes: usize,
}

impl PageLoader<'_> {
    fn load(
        &mut self,
        path: &Path,
        ranges: impl FnOnce(&Rope) -> Result<Vec<Range<usize>>>,
    ) -> Result<bool> {
        self.cancellation.check()?;
        if self.documents.len() == RESULT_PAGE_FILES || self.bytes >= RESULT_PAGE_BYTES {
            return Ok(false);
        }
        ensure!(
            path.is_absolute(),
            "result document requires an absolute path"
        );
        let path = if self.live.contains_key(path) {
            path.to_owned()
        } else {
            self.workspace
                .filesystem
                .canonicalize(path)
                .with_context(|| format!("resolve {}", path.display()))?
        };
        let live = self.live.get(&path);
        if let Some(document) = self.documents.iter_mut().find(|doc| doc.path == path) {
            let rope = match &document.source {
                ResultSource::File(rope) => rope,
                ResultSource::Live { .. } => {
                    &live.expect("a live result has a captured document").rope
                }
            };
            document.ranges.extend(ranges(rope)?);
            return Ok(true);
        }
        let rope = if let Some(document) = live {
            document.rope.clone()
        } else {
            let metadata = self
                .workspace
                .filesystem
                .metadata(&path)
                .with_context(|| format!("inspect {}", path.display()))?;
            ensure!(
                metadata.is_file(),
                "{} is not a regular file",
                path.display()
            );
            if !self.documents.is_empty()
                && metadata.len() > (RESULT_PAGE_BYTES - self.bytes) as u64
            {
                return Ok(false);
            }
            let file = self.workspace.open_cancellable(&path, self.cancellation)?;
            Rope::from_reader(file).with_context(|| format!("read {}", path.display()))?
        };
        let bytes = self.bytes + rope.len_bytes();
        if !self.documents.is_empty() && bytes > RESULT_PAGE_BYTES {
            return Ok(false);
        }
        let ranges =
            ranges(&rope).with_context(|| format!("resolve ranges in {}", path.display()))?;
        self.bytes = bytes;
        let source = match live {
            Some(document) => ResultSource::Live {
                buffer_id: document.buffer_id,
                version: document.version,
            },
            None => ResultSource::File(rope),
        };
        self.documents.push(ResolvedDocument {
            path,
            source,
            ranges,
        });
        Ok(true)
    }

    fn references(
        &mut self,
        locations: &[ReferenceLocation],
        reference_range: fn(&Rope, &ReferenceLocation) -> Option<Range<usize>>,
    ) -> Result<Option<ResultCursor>> {
        let mut offset = 0;
        let page = &locations[..locations.len().min(RESULT_PAGE_RANGES)];
        for group in page.chunk_by(|a, b| a.path == b.path) {
            if !self.load(&group[0].path, |rope| {
                group
                    .iter()
                    .map(|location| {
                        reference_range(rope, location)
                            .context("reference is outside the current document")
                    })
                    .collect()
            })? {
                break;
            }
            offset += group.len();
        }
        Ok((offset < locations.len()).then_some(ResultCursor::References(offset)))
    }

    fn search(&mut self, pattern: &str, start: Option<&SearchCursor>) -> Result<ResultCursor> {
        let QueryResult::Search {
            mut matches,
            mut next,
        } = self
            .workspace
            .search_documents(pattern, start, self.cancellation, &self.live)?
        else {
            bail!("workspace search returned an unexpected result");
        };
        let regex = zess_filter::compile_smart_regex(pattern)?;
        let mut offset = 0;
        for group in matches.chunk_by(|a, b| a.path == b.path) {
            let first = &group[0];
            let path = self.workspace.root.join(&first.path);
            let cancellation = self.cancellation;
            if !self.load(&path, |rope| {
                let mut ranges = Vec::new();
                let mut lines = group.iter().peekable();
                let mut base = 0;
                for (row, line) in rope.to_string().split_inclusive('\n').enumerate() {
                    cancellation.check()?;
                    let Some(found) = lines.peek() else { break };
                    if found.line == row {
                        let text = line
                            .strip_suffix('\n')
                            .map_or(line, |text| text.strip_suffix('\r').unwrap_or(text));
                        let offsets = regex.find_iter(text).map(|m| m.range());
                        let actual = crate::search::character_ranges(text, offsets)
                            .skip_while(|r| r.start < found.ranges[0].start)
                            .take(found.ranges.len());
                        ensure!(
                            actual.eq(found.ranges.iter().cloned()),
                            "search matches changed while opening the file"
                        );
                        ranges.extend(found.ranges.iter().map(|r| base + r.start..base + r.end));
                        lines.next();
                    }
                    base += line.chars().count();
                }
                ensure!(lines.next().is_none(), "search line no longer exists");
                Ok(ranges)
            })? {
                next = Some(SearchCursor {
                    path: first.path.clone(),
                    line: first.line,
                    column: Some(first.ranges[0].start),
                });
                break;
            }
            offset += group.len();
        }
        matches.truncate(offset);
        Ok(ResultCursor::Search { next, matches })
    }
}
