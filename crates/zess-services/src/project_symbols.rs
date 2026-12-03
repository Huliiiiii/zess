use std::{
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::mpsc::TryRecvError,
};

use anyhow::{Context, Result};
use zess_git::{ComparisonContent, DiffSide, DiffTarget, Repository, UnsupportedIndexEntry};
use zess_plugin::{OutlineSymbol, SymbolSourceFingerprint};

use crate::{Cancellation, Job, JobScheduler, NativeServices, Workspace};

pub struct SymbolSourceText {
    pub text: String,
    pub language: Option<String>,
}

pub struct ProjectSymbolSource {
    pub side: DiffSide,
    pub target: DiffTarget,
    pub live: Option<SymbolSourceText>,
}

pub struct ScannedSymbol {
    pub side: DiffSide,
    pub target: DiffTarget,
    pub symbol: OutlineSymbol,
    pub source: SymbolSourceFingerprint,
}

type ScanResult = Result<Vec<ScannedSymbol>>;

pub struct ProjectSymbolTask(Job<ScanResult>);

impl ProjectSymbolTask {
    pub fn poll(&self) -> Result<Option<Vec<ScannedSymbol>>> {
        match self.0.result.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => anyhow::bail!("project symbol scan stopped"),
        }
    }
}

impl Drop for ProjectSymbolTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct SymbolValidationTask(Job<Result<bool>>);

impl SymbolValidationTask {
    pub fn poll(&self) -> Result<Option<bool>> {
        match self.0.result.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => anyhow::bail!("symbol validation stopped"),
        }
    }
}

impl Drop for SymbolValidationTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn fingerprint(text: &str) -> SymbolSourceFingerprint {
    SymbolSourceFingerprint(xxhash_rust::xxh3::xxh3_128(text.as_bytes()).to_le_bytes())
}

fn worktree_source(
    workspace: &Workspace,
    repository: &Repository,
    path: &Path,
    live: Option<SymbolSourceText>,
    cancellation: &Cancellation,
) -> Result<Option<SymbolSourceText>> {
    if !workspace.is_index_document(path)? {
        return Ok(None);
    }
    match repository.index_snapshot(path, cancellation) {
        Ok(ComparisonContent::Text(_)) => {}
        Ok(ComparisonContent::Binary) => return Ok(None),
        Err(error) if error.is::<UnsupportedIndexEntry>() => return Ok(None),
        Err(error) => return Err(error),
    }
    if live.is_some() {
        return Ok(live);
    }
    let file = match workspace.filesystem.open_read(path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(match ComparisonContent::read_text(file)? {
        ComparisonContent::Text(text) => Some(SymbolSourceText {
            text,
            language: None,
        }),
        ComparisonContent::Binary => None,
    })
}

impl NativeServices {
    pub fn start_project_symbols(
        &mut self,
        sources: Vec<ProjectSymbolSource>,
        parse: impl Fn(&Path, SymbolSourceText) -> Result<Vec<OutlineSymbol>> + Send + 'static,
    ) -> Result<ProjectSymbolTask> {
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(self.workspace.clone())?);
        }
        let task = self
            .scheduler
            .as_ref()
            .unwrap()
            .start_project_symbols(move |workspace, cancellation| {
                let repository = workspace.repository()?;
                let mut symbols = Vec::new();
                for ProjectSymbolSource { side, target, live } in sources {
                    cancellation.check()?;
                    let relative = Path::new(&target.path);
                    anyhow::ensure!(
                        relative
                            .components()
                            .all(|part| matches!(part, Component::Normal(_))),
                        "invalid Project Diff path: {}",
                        target.path.escape_debug(),
                    );
                    let path = workspace.root.join(relative);
                    let source = match side {
                        DiffSide::Staged => repository
                            .staged_comparison_text(&target, cancellation)
                            .map(|text| {
                                text.map(|text| SymbolSourceText {
                                    text,
                                    language: None,
                                })
                            }),
                        DiffSide::Unstaged => {
                            worktree_source(workspace, &repository, &path, live, cancellation)
                        }
                    }
                    .with_context(|| format!("read symbols from {}", target.path.escape_debug()))?;
                    let Some(source) = source else {
                        continue;
                    };
                    let identity = fingerprint(&source.text);
                    let file_symbols = parse(&path, source).with_context(|| {
                        format!("parse symbols in {}", target.path.escape_debug())
                    })?;
                    symbols.extend(file_symbols.into_iter().map(|symbol| ScannedSymbol {
                        side,
                        source: identity,
                        target: target.clone(),
                        symbol,
                    }));
                }
                Ok(symbols)
            })?
            .context("background workers are busy")?;
        Ok(ProjectSymbolTask(task))
    }

    pub fn start_symbol_validation(
        &mut self,
        text: String,
        expected: SymbolSourceFingerprint,
        clean_worktree: Option<PathBuf>,
    ) -> Result<SymbolValidationTask> {
        let task = self
            .scheduler
            .as_ref()
            .context("Git comparison did not initialize background workers")?
            .start_project_symbols(move |workspace, cancellation| {
                cancellation.check()?;
                if fingerprint(&text) != expected {
                    return Ok(false);
                }
                let Some(path) = clean_worktree else {
                    return Ok(true);
                };
                let file = match workspace.filesystem.open_read(&path) {
                    Ok(file) => file,
                    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(false),
                    Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
                };
                Ok(matches!(ComparisonContent::read_text(file)?, ComparisonContent::Text(disk) if disk == text))
            })?
            .context("background workers are busy")?;
        Ok(SymbolValidationTask(task))
    }
}
