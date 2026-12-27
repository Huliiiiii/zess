use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use zess_error::SharedError;
use zess_git::ignore::IgnoreFiles;
use zess_git::{DiffSource, DiffTarget};
use zess_platform::FileSystem;
use zess_plugin::QueryWatch;
use zess_watcher::{Watch, WatchBackend, WatchEvent, WatchEventKind, WatchLease, WatchRegistry};

use crate::QueryRequest;
use crate::fs_cache;
use crate::jobs::{Cancellation, Job, JobScheduler};
use crate::workspace::Workspace;

const INVALIDATION_INTERVAL: Duration = Duration::from_millis(100);

#[cfg(test)]
mod tests;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) enum QueryKey {
    OpenFile(PathBuf),
    Filesystem(PathBuf),
    WorkspaceSearch,
    GitStatus,
    GitDecorations,
    GitIndexDocument(PathBuf),
    GitStagedDocument(zess_git::DiffTarget),
    GitLog,
    GitCommitFiles {
        commit: String,
        path: Option<String>,
    },
    GitBlob {
        commit: String,
        path: Option<String>,
    },
    GitCommitDiff {
        commit: String,
        path: String,
        original_path: Option<String>,
    },
    GitDiff {
        path: PathBuf,
        original: Option<PathBuf>,
    },
    GitDiffFiles {
        source: DiffSource,
        files: Vec<DiffTarget>,
    },
}

impl QueryKey {
    pub(crate) fn from_watch(watch: &QueryWatch) -> Result<Self> {
        match watch {
            QueryWatch::Directory { path } | QueryWatch::FilePreview { path } => {
                Self::filesystem(path)
            }
            QueryWatch::GitStatus => Ok(Self::GitStatus),
            QueryWatch::GitDecorations => Ok(Self::GitDecorations),
            QueryWatch::GitLog => Ok(Self::GitLog),
            QueryWatch::GitCommitFiles { commit } => Ok(Self::GitCommitFiles {
                commit: commit.clone(),
                path: None,
            }),
            QueryWatch::GitDiffFiles { source, files } => Self::diff_files(source, files),
            QueryWatch::Script {
                operation,
                argument,
            } => crate::script_query::watch(operation, argument),
        }
    }

    pub(crate) fn from_request(request: &QueryRequest) -> Result<Self> {
        match request {
            QueryRequest::ReadFile { path } | QueryRequest::ReadComparisonFile { path } => {
                anyhow::ensure!(
                    path.is_absolute(),
                    "file observation requires an absolute path"
                );
                Ok(Self::OpenFile(path.clone()))
            }
            QueryRequest::List { path } | QueryRequest::Preview { path, .. } => {
                Self::filesystem(path)
            }
            QueryRequest::Search { .. } => Ok(Self::WorkspaceSearch),
            QueryRequest::Status {} | QueryRequest::StatusCounts { .. } => Ok(Self::GitStatus),
            QueryRequest::GitDecorations {} => Ok(Self::GitDecorations),
            QueryRequest::Log {} => Ok(Self::GitLog),
            QueryRequest::CommitFiles { commit } => Ok(Self::GitCommitFiles {
                commit: commit.clone(),
                path: None,
            }),
            QueryRequest::Blob { commit, path } => Ok(Self::GitBlob {
                commit: commit.clone(),
                path: Some(path.clone()),
            }),
            QueryRequest::IndexDocument { path } => Ok(Self::GitIndexDocument(path.clone())),
            QueryRequest::StagedDocument { target } => Ok(Self::GitStagedDocument(target.clone())),
            QueryRequest::CommitDiff {
                commit,
                path,
                original_path,
            } => Ok(Self::GitCommitDiff {
                commit: commit.clone(),
                path: path.clone(),
                original_path: original_path.clone(),
            }),
            QueryRequest::Diff {
                path,
                original_path,
                ..
            } => Self::diff(path, original_path.as_deref()),
            QueryRequest::DiffFiles { source, files, .. } => Self::diff_files(source, files),
        }
    }

    pub(super) fn filesystem(relative: &str) -> Result<Self> {
        let path = fs_cache::key(relative)?;
        Ok(Self::Filesystem(path))
    }

    pub(super) fn diff(path: &str, original: Option<&str>) -> Result<Self> {
        Ok(Self::GitDiff {
            path: fs_cache::key(path)?,
            original: original.map(fs_cache::key).transpose()?,
        })
    }

    pub(super) fn diff_files(source: &DiffSource, files: &[DiffTarget]) -> Result<Self> {
        for target in files {
            fs_cache::key(&target.path)?;
            if let Some(original) = &target.original_path {
                fs_cache::key(original)?;
            }
        }
        Ok(Self::GitDiffFiles {
            source: source.clone(),
            files: files.to_owned(),
        })
    }
}

#[derive(Default)]
struct Signal {
    invalidation: Mutex<Invalidation>,
    notifications: AtomicU64,
    revision: AtomicU64,
}

#[derive(Default)]
enum Invalidation {
    #[default]
    Clean,
    Dependencies,
}

impl Signal {
    fn invalidate(&self) {
        self.notifications.fetch_add(1, Ordering::Relaxed);
        *self.invalidation.lock().unwrap() = Invalidation::Dependencies;
    }
}

pub(crate) struct Query {
    pub(crate) key: QueryKey,
    signal: Arc<Signal>,
    binding: Mutex<Binding>,
}

impl Query {
    pub(crate) fn revision(&self) -> u64 {
        self.signal.revision.load(Ordering::Relaxed)
    }

    pub(crate) fn registration(&self) -> Arc<Registration> {
        self.binding.lock().unwrap().registration.clone()
    }

    pub(crate) fn cache_is_current(&self, registration: &Arc<Registration>) -> bool {
        let binding = self.binding.lock().unwrap();
        Arc::ptr_eq(&binding.registration, registration)
            && matches!(registration.ready(), Ok(true))
            && matches!(
                *self.signal.invalidation.lock().unwrap(),
                Invalidation::Clean
            )
    }
}

pub(crate) struct Registration(Mutex<RegistrationState>);

enum RegistrationState {
    Pending,
    Ready,
    Failed(SharedError),
}

impl Registration {
    const fn new() -> Self {
        Self(Mutex::new(RegistrationState::Pending))
    }

    pub(crate) fn ready(&self) -> Result<bool, SharedError> {
        match &*self.0.lock().unwrap() {
            RegistrationState::Pending => Ok(false),
            RegistrationState::Ready => Ok(true),
            RegistrationState::Failed(error) => Err(error.clone()),
        }
    }
}

/// Keeps a query's watches alive and tracks this consumer's acknowledged changes.
#[derive(Clone)]
pub struct Observation {
    query: Arc<Query>,
    seen: u64,
    pending: u64,
}

impl Observation {
    pub(crate) fn new(query: Arc<Query>) -> Self {
        let revision = query.revision();
        Self {
            query,
            seen: revision,
            pending: revision,
        }
    }

    /// Includes notifications that have yet to trigger a refresh. Compare
    /// samples from the same observation to detect events during a read.
    pub fn notification_count(&self) -> u64 {
        self.query.signal.notifications.load(Ordering::Relaxed)
    }

    pub fn changed(&mut self) -> bool {
        self.pending = self.query.revision();
        self.pending != self.seen
    }

    /// Acknowledges the revision captured by the last `changed` call.
    pub const fn acknowledge(&mut self) {
        self.seen = self.pending;
    }
}

struct Binding {
    watch: Option<WatchLease>,
    registration: Arc<Registration>,
    last_invalidation: Option<Instant>,
}

struct RegistrationAttempt {
    query: Weak<Query>,
    registration: Arc<Registration>,
}

impl RegistrationAttempt {
    fn new(query: &Arc<Query>) -> Self {
        Self {
            query: Arc::downgrade(query),
            registration: query.registration(),
        }
    }

    fn publish(self, result: Result<WatchLease>) -> Result<(), SharedError> {
        let Some(query) = self.query.upgrade() else {
            return Ok(());
        };
        let mut binding = query.binding.lock().unwrap();
        if !Arc::ptr_eq(&binding.registration, &self.registration) {
            return Ok(());
        }
        match result {
            Ok(watch) => {
                let previous = binding.watch.replace(watch);
                *self.registration.0.lock().unwrap() = RegistrationState::Ready;
                // Editor files are read before registration and need an initial refresh.
                if binding.last_invalidation.is_none() && matches!(query.key, QueryKey::OpenFile(_))
                {
                    query.signal.revision.fetch_add(1, Ordering::Relaxed);
                }
                drop(binding);
                drop(previous);
                Ok(())
            }
            Err(error) => {
                let error = SharedError::from(error);
                *self.registration.0.lock().unwrap() = RegistrationState::Failed(error.clone());
                Err(error)
            }
        }
    }
}

#[derive(Default)]
enum Preparation {
    #[default]
    Idle,
    WaitingQueue(RegistrationAttempt),
    Reconciling(Job<Result<()>>),
    Running {
        attempt: RegistrationAttempt,
        job: Job<Result<WatchLease>>,
    },
}

struct WatchRequest {
    registry: WatchRegistry,
    query: Weak<Query>,
    signal: Arc<Signal>,
    key: QueryKey,
}

impl WatchRequest {
    fn execute(&self, workspace: &Workspace, cancellation: &Cancellation) -> Result<WatchLease> {
        let check = || {
            cancellation.check()?;
            anyhow::ensure!(
                self.query.strong_count() > 0,
                "watch subscription was released"
            );
            Ok::<_, anyhow::Error>(())
        };
        check()?;
        let plan = Plan::new(workspace, &self.key)?;
        check()?;
        let listener = Listener {
            signal: Arc::downgrade(&self.signal),
            metadata: plan.metadata,
            history: matches!(self.key, QueryKey::GitLog),
            index_writes: matches!(
                self.key,
                QueryKey::GitStatus
                    | QueryKey::GitDiff { .. }
                    | QueryKey::GitDiffFiles {
                        source: DiffSource::Changes { .. },
                        ..
                    }
            )
            .then(|| workspace.index_writes.clone()),
        };
        self.registry
            .subscribe(plan.dependencies, move |event, watch| {
                listener.notify(event, watch);
            })
    }
}

pub(crate) struct Queries {
    entries: HashMap<QueryKey, Weak<Query>>,
    registry: WatchRegistry,
    pending: VecDeque<RegistrationAttempt>,
    preparation: Preparation,
    errors: VecDeque<SharedError>,
}

impl Queries {
    pub(crate) fn new(backend: Arc<dyn WatchBackend>) -> Self {
        Self {
            entries: HashMap::new(),
            registry: WatchRegistry::new(backend),
            pending: VecDeque::new(),
            preparation: Preparation::Idle,
            errors: VecDeque::new(),
        }
    }

    pub(crate) fn acquire(
        &mut self,
        key: QueryKey,
        scheduler: &JobScheduler,
    ) -> (Arc<Query>, bool) {
        self.entries.retain(|_, query| query.strong_count() > 0);
        if let Some(query) = self.entries.get(&key).and_then(Weak::upgrade) {
            if query.registration().ready().is_err() {
                query.binding.lock().unwrap().registration = Arc::new(Registration::new());
                self.pending.push_back(RegistrationAttempt::new(&query));
            }
            self.advance(scheduler);
            return (query, false);
        }
        let query = Arc::new(Query {
            key: key.clone(),
            signal: Arc::default(),
            binding: Mutex::new(Binding {
                watch: None,
                registration: Arc::new(Registration::new()),
                last_invalidation: None,
            }),
        });
        self.entries.insert(key, Arc::downgrade(&query));
        self.pending.push_back(RegistrationAttempt::new(&query));
        self.advance(scheduler);
        (query, true)
    }

    pub(crate) fn advance(&mut self, scheduler: &JobScheduler) {
        if let Preparation::Reconciling(job) = &self.preparation {
            match job.result.try_recv() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.errors.push_back(SharedError::from(error)),
                Err(TryRecvError::Empty) => return,
                Err(error @ TryRecvError::Disconnected) => {
                    self.errors.push_back(SharedError::from(anyhow!(error)));
                }
            }
            self.preparation = Preparation::Idle;
        }
        if let Preparation::Running { attempt, job } = &self.preparation {
            if attempt.query.strong_count() == 0 {
                job.cancel();
            }
            let result = match job.result.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(error @ TryRecvError::Disconnected) => Some(Err(
                    anyhow!(error).context("watch preparation stopped without a result")
                )),
            };
            let Some(result) = result else {
                return;
            };
            let Preparation::Running { attempt, .. } = std::mem::take(&mut self.preparation) else {
                unreachable!()
            };
            if let Err(error) = attempt.publish(result) {
                self.errors.push_back(error);
            }
        }
        loop {
            let attempt = match std::mem::take(&mut self.preparation) {
                Preparation::Idle => {
                    let Some(attempt) = self.pending.pop_front() else {
                        if self.registry.needs_reconcile() {
                            let registry = self.registry.clone();
                            match scheduler.start_task(move |_, _| registry.reconcile()) {
                                Ok(Some(job)) => self.preparation = Preparation::Reconciling(job),
                                Ok(None) => {}
                                Err(error) => self.errors.push_back(SharedError::from(error)),
                            }
                        }
                        return;
                    };
                    attempt
                }
                Preparation::WaitingQueue(attempt) => attempt,
                Preparation::Running { .. } | Preparation::Reconciling(_) => unreachable!(),
            };
            let Some(query) = attempt.query.upgrade() else {
                continue;
            };
            if !Arc::ptr_eq(&query.registration(), &attempt.registration) {
                continue;
            }
            let request = WatchRequest {
                registry: self.registry.clone(),
                query: attempt.query.clone(),
                signal: query.signal.clone(),
                key: query.key.clone(),
            };
            self.preparation = match scheduler
                .start_task(move |workspace, cancellation| request.execute(workspace, cancellation))
            {
                Ok(Some(job)) => Preparation::Running { attempt, job },
                Ok(None) => Preparation::WaitingQueue(attempt),
                Err(error) => {
                    if let Err(error) = attempt.publish(Err(error)) {
                        self.errors.push_back(error);
                    }
                    Preparation::Idle
                }
            };
            return;
        }
    }

    pub(crate) fn refresh(&mut self, query: &Arc<Query>) -> bool {
        let mut binding = query.binding.lock().unwrap();
        if matches!(binding.registration.ready(), Ok(false))
            || binding
                .last_invalidation
                .is_some_and(|last| last.elapsed() < INVALIDATION_INTERVAL)
        {
            return false;
        }
        let invalidation = std::mem::take(&mut *query.signal.invalidation.lock().unwrap());
        match invalidation {
            Invalidation::Clean => return false,
            Invalidation::Dependencies => {
                binding.registration = Arc::new(Registration::new());
                self.pending.push_back(RegistrationAttempt {
                    query: Arc::downgrade(query),
                    registration: binding.registration.clone(),
                });
            }
        }
        binding.last_invalidation = Some(Instant::now());
        query.signal.revision.fetch_add(1, Ordering::Relaxed);
        drop(binding);
        true
    }

    pub(crate) fn poll(&mut self, scheduler: &JobScheduler) -> (Vec<QueryKey>, Result<()>) {
        self.advance(scheduler);
        self.entries.retain(|_, query| query.strong_count() > 0);
        let live = self
            .entries
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        let mut changed = Vec::new();
        for query in live {
            if self.refresh(&query) {
                changed.push(query.key.clone());
            }
        }
        self.advance(scheduler);
        let error = self
            .errors
            .pop_front()
            .map(anyhow::Error::from)
            .or_else(|| self.registry.take_error());
        (changed, error.map_or(Ok(()), Err))
    }

    pub(crate) fn len(&self) -> usize {
        self.entries
            .values()
            .filter(|query| query.strong_count() > 0)
            .count()
    }

    pub(crate) fn watched_paths(&self) -> usize {
        self.registry.watched_paths()
    }
}

impl Drop for Queries {
    fn drop(&mut self) {
        if let Preparation::Running { job, .. } = &self.preparation {
            job.cancel();
        }
    }
}

struct Listener {
    signal: Weak<Signal>,
    metadata: Vec<PathBuf>,
    history: bool,
    index_writes: Option<IndexWrites>,
}

impl Listener {
    fn notify(&self, event: &WatchEvent, watch: &Watch) {
        let accepted = event.rescan
            || event.paths.is_empty()
            || event.paths.iter().any(|path| {
                let git_artifact = !matches!(event.kind, WatchEventKind::Other)
                    && self.metadata.iter().any(|directory| {
                        let Ok(relative) = path.strip_prefix(directory) else {
                            return false;
                        };
                        let mut components = relative.components();
                        let Some(first) = components.next() else {
                            return false;
                        };
                        let first = first.as_os_str();
                        // Private indexes and object storage don't change the public Index or refs.
                        // Keep objects/info, including repository alternates, observable.
                        first
                            .as_encoded_bytes()
                            .starts_with(zess_git::INDEX_STAGING_PREFIX.as_bytes())
                            || (first == "objects"
                                && components
                                    .next()
                                    .is_none_or(|part| part.as_os_str() != "info"))
                    });
                let git_metadata = self
                    .metadata
                    .iter()
                    .any(|directory| path.starts_with(directory));
                let name = path.file_name().map(std::ffi::OsStr::as_encoded_bytes);
                let lock_file = name.is_some_and(|name| name.ends_with(b".lock"));
                let shared_index = name.is_some_and(|name| name.starts_with(b"sharedindex."));
                let at_git_root = path
                    .parent()
                    .is_some_and(|parent| self.metadata.iter().any(|dir| dir == parent));
                // Git updates the mtime of the content-addressed shared index on read.
                // Some watch backends report only a generic modification for that update.
                let shared_index_refresh =
                    matches!(event.kind, WatchEventKind::Modify) && shared_index && at_git_root;
                let index_change = at_git_root && (name == Some(b"index") || shared_index);
                !(git_artifact
                    || git_metadata && lock_file
                    || shared_index_refresh
                    || self.history && index_change)
                    && watch.matches(path)
            });
        if accepted && let Some(signal) = self.signal.upgrade() {
            if let Some(writes) = &self.index_writes
                && let Some(index) = self.known_index_event(event)
                && writes.covers_event(index, &signal)
            {
                return;
            }
            // Rescan can hide path-identity changes, including symlink retargets.
            // Rebuild logical dependencies while reusing valid physical watches.
            signal.invalidate();
        }
    }

    fn known_index_event<'a>(&self, event: &'a WatchEvent) -> Option<&'a Path> {
        if event.rescan
            || !matches!(
                event.kind,
                WatchEventKind::Create
                    | WatchEventKind::ModifyData
                    | WatchEventKind::Modify
                    | WatchEventKind::Rename
            )
        {
            return None;
        }
        let index = event.paths.iter().find(|path| {
            path.file_name().is_some_and(|name| name == "index")
                && path
                    .parent()
                    .is_some_and(|parent| self.metadata.iter().any(|directory| directory == parent))
        })?;
        event
            .paths
            .iter()
            .all(|path| {
                path == index || {
                    path.parent() == index.parent()
                        && path.file_name().is_some_and(|name| name == "index.lock")
                }
            })
            .then_some(index.as_path())
    }
}

#[derive(Default)]
struct IndexWriteState {
    active: usize,
    overlapping: bool,
    covered: Option<zess_git::GitIndexVersion>,
    deferred: Vec<(PathBuf, Weak<Signal>)>,
}

#[derive(Clone)]
pub(crate) struct IndexWrites {
    state: Arc<Mutex<IndexWriteState>>,
    filesystem: Arc<dyn FileSystem>,
}

impl IndexWrites {
    pub(crate) fn new(filesystem: Arc<dyn FileSystem>) -> Self {
        Self {
            state: Arc::default(),
            filesystem,
        }
    }

    pub(crate) fn begin(&self) -> PendingIndexWrite {
        let mut state = self.state.lock().unwrap();
        state.active += 1;
        state.overlapping |= state.active > 1;
        state.covered = None;
        drop(state);
        PendingIndexWrite {
            writes: self.clone(),
            covered: None,
        }
    }

    fn covers_event(&self, index: &Path, signal: &Arc<Signal>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.active != 0 {
            let signal = Arc::downgrade(signal);
            if !state
                .deferred
                .iter()
                .any(|(path, pending)| path == index && Weak::ptr_eq(pending, &signal))
            {
                state.deferred.push((index.to_owned(), signal));
            }
            return true;
        }
        state.covered.as_ref().is_some_and(|version| {
            version.path == index && version.matches(self.filesystem.as_ref())
        })
    }
}

pub(crate) struct PendingIndexWrite {
    writes: IndexWrites,
    covered: Option<zess_git::GitIndexVersion>,
}

impl PendingIndexWrite {
    pub(crate) fn observed(mut self, version: zess_git::GitIndexVersion) {
        self.covered = Some(version);
    }
}

impl Drop for PendingIndexWrite {
    fn drop(&mut self) {
        let mut state = self.writes.state.lock().unwrap();
        state.active -= 1;
        if state.active != 0 {
            return;
        }
        let isolated = !std::mem::take(&mut state.overlapping);
        let covered = self
            .covered
            .take()
            .filter(|version| isolated && version.matches(self.writes.filesystem.as_ref()));
        for (path, signal) in state.deferred.drain(..) {
            if covered.as_ref().is_none_or(|version| version.path != path)
                && let Some(signal) = signal.upgrade()
            {
                signal.invalidate();
            }
        }
        state.covered = covered;
    }
}

struct Plan<'a> {
    filesystem: &'a dyn FileSystem,
    dependencies: Vec<Watch>,
    metadata: Vec<PathBuf>,
}

impl<'a> Plan<'a> {
    fn new(workspace: &'a Workspace, key: &QueryKey) -> Result<Self> {
        let mut plan = Self {
            filesystem: workspace.filesystem.as_ref(),
            dependencies: Vec::new(),
            metadata: Vec::new(),
        };
        match key {
            QueryKey::OpenFile(path) => {
                plan.exact(path)?;
                if let Ok(target) = plan.filesystem.canonicalize(path)
                    && target != *path
                {
                    plan.exact(&target)?;
                }
            }
            QueryKey::Filesystem(relative) => {
                plan.watch_filesystem(workspace, relative)?;
            }
            QueryKey::WorkspaceSearch
            | QueryKey::GitCommitFiles { .. }
            | QueryKey::GitBlob { .. }
            | QueryKey::GitCommitDiff { .. }
            | QueryKey::GitDiffFiles {
                source: DiffSource::Commit { .. },
                ..
            } => {}
            QueryKey::GitStatus
            | QueryKey::GitDecorations
            | QueryKey::GitIndexDocument(_)
            | QueryKey::GitStagedDocument(_)
            | QueryKey::GitLog
            | QueryKey::GitDiff { .. }
            | QueryKey::GitDiffFiles {
                source: DiffSource::Changes { .. },
                ..
            } => {
                let repository = plan.watch_git_repository(&workspace.root)?;
                match key {
                    QueryKey::GitStatus | QueryKey::GitDecorations => {
                        plan.exact_and_tree(&workspace.root)?;
                        if let Some(repository) = repository {
                            let ignores = workspace.git_queries.ignore_files(&workspace.root);
                            plan.ignore_rules(&workspace.root, Some(repository), &ignores)?;
                        }
                    }
                    QueryKey::GitDiff { path, original } => {
                        let path =
                            workspace.path(path.to_str().context("Git path is not UTF-8")?)?;
                        plan.exact_and_tree(&path)?;
                        if let Some(original) = original {
                            let original = workspace
                                .path(original.to_str().context("Git path is not UTF-8")?)?;
                            plan.exact_and_tree(&original)?;
                        }
                    }
                    QueryKey::GitIndexDocument(path) => {
                        anyhow::ensure!(
                            path.starts_with(&workspace.root),
                            "document is outside the Git workspace"
                        );
                        plan.watch_comparison_file(path, repository.unwrap_or(&workspace.root))?;
                    }
                    QueryKey::GitStagedDocument(target) => {
                        plan.watch_comparison_file(
                            &workspace.path(&target.path)?,
                            repository.unwrap_or(&workspace.root),
                        )?;
                        if let Some(original) = &target.original_path {
                            plan.exact(&workspace.path(original)?)?;
                        }
                    }
                    QueryKey::GitDiffFiles { files, .. } => {
                        for target in files {
                            let path = workspace.path(&target.path)?;
                            plan.watch_comparison_file(
                                &path,
                                repository.unwrap_or(&workspace.root),
                            )?;
                            if let Some(original) = &target.original_path {
                                plan.exact(&workspace.path(original)?)?;
                            }
                        }
                    }
                    QueryKey::GitLog => {}
                    QueryKey::OpenFile(_)
                    | QueryKey::Filesystem(_)
                    | QueryKey::WorkspaceSearch
                    | QueryKey::GitCommitFiles { .. }
                    | QueryKey::GitBlob { .. }
                    | QueryKey::GitCommitDiff { .. } => unreachable!(),
                }
            }
        }
        Ok(plan)
    }

    fn watch_comparison_file(&mut self, path: &Path, root: &Path) -> Result<()> {
        self.exact(path)?;
        for directory in path
            .parent()
            .context("Git target has no parent")?
            .ancestors()
        {
            self.exact(&directory.join(".gitattributes"))?;
            if directory == root {
                break;
            }
        }
        Ok(())
    }

    fn watch_filesystem(&mut self, workspace: &Workspace, relative: &Path) -> Result<()> {
        let path = if self.filesystem.try_exists(&workspace.root)? {
            workspace.path(relative.to_str().context("filesystem path is not UTF-8")?)?
        } else {
            workspace.root.join(relative)
        };
        self.exact(&path)?;
        if self
            .filesystem
            .metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir())
        {
            self.directory(&path, false)?;
            let directory = self
                .filesystem
                .canonicalize(&path)
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            // require_git(false) also applies rules above the repository.
            let ignores = workspace.git_queries.ignore_files(&directory);
            for ancestor in directory.ancestors() {
                self.exact(&ancestor.join(".git"))?;
                if Some(ancestor) == ignores.worktree.as_deref() {
                    break;
                }
            }
            self.ignore_rules(&directory, None, &ignores)?;
        } else if let Ok(target) = self.filesystem.canonicalize(&path)
            && target != path
            && target.starts_with(&workspace.root)
        {
            self.exact(&target)?;
        }
        Ok(())
    }

    fn watch_git_repository<'root>(&mut self, root: &'root Path) -> Result<Option<&'root Path>> {
        let metadata = zess_git::metadata_directories_with_file_system(root, self.filesystem)?;
        for directory in &metadata {
            self.exact_and_tree(directory)?;
        }
        self.metadata = metadata;
        for ancestor in root.ancestors() {
            let marker = ancestor.join(".git");
            self.exact(&marker)?;
            if self.filesystem.metadata(&marker).is_ok() {
                return Ok(Some(ancestor));
            }
        }
        Ok(None)
    }

    fn exact_and_tree(&mut self, path: &Path) -> Result<()> {
        self.exact(path)?;
        if self
            .filesystem
            .metadata(path)
            .is_ok_and(|metadata| metadata.is_dir())
        {
            self.directory(path, true)?;
        }
        Ok(())
    }

    fn directory(&mut self, path: &Path, recursive: bool) -> Result<()> {
        let path = self
            .filesystem
            .canonicalize(path)
            .with_context(|| format!("cannot resolve watch directory {}", path.display()))?;
        self.push(if recursive {
            Watch::Tree(path)
        } else {
            Watch::Directory(path)
        });
        Ok(())
    }

    fn exact(&mut self, path: &Path) -> Result<()> {
        let mut pending = vec![path.to_owned()];
        let mut followed = HashSet::new();
        while let Some(path) = pending.pop() {
            self.exact_entry(&path)?;
            for ancestor in path.ancestors() {
                let Ok(target) = self.filesystem.read_link(ancestor) else {
                    continue;
                };
                let parent = self
                    .filesystem
                    .canonicalize(ancestor.parent().context("symbolic link has no parent")?)
                    .with_context(|| {
                        format!("cannot resolve symbolic link parent {}", ancestor.display())
                    })?;
                let entry = parent.join(ancestor.file_name().context("symbolic link has no name")?);
                if followed.insert(entry.clone()) {
                    self.exact_entry(&entry)?;
                    pending.push(parent.join(target));
                }
            }
        }
        Ok(())
    }

    fn exact_entry(&mut self, path: &Path) -> Result<()> {
        if path.parent().is_none() {
            return self.directory(path, false);
        }
        if path.file_name().is_none() {
            let target = self
                .filesystem
                .canonicalize(path)
                .with_context(|| format!("cannot resolve watch path {}", path.display()))?;
            return self.exact_entry(&target);
        }
        let mut target = path;
        let mut directory = path
            .parent()
            .context("cannot watch a path without a parent")?;
        loop {
            match self.filesystem.metadata(directory) {
                Ok(metadata) if metadata.is_dir() => break,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot inspect watch directory {}", directory.display())
                    });
                }
            }
            target = directory;
            directory = directory
                .parent()
                .context("cannot find an existing watch directory")?;
        }
        let target = target.strip_prefix(directory)?;
        let directory = self
            .filesystem
            .canonicalize(directory)
            .with_context(|| format!("cannot resolve watch directory {}", directory.display()))?;
        self.push(Watch::Exact(directory.join(target)));
        Ok(())
    }

    fn ignore_rules(
        &mut self,
        directory: &Path,
        boundary: Option<&Path>,
        ignore_files: &IgnoreFiles,
    ) -> Result<()> {
        for ancestor in directory.ancestors() {
            self.exact(&ancestor.join(".gitignore"))?;
            if Some(ancestor) == boundary {
                break;
            }
        }
        for path in ignore_files
            .global
            .iter()
            .chain(&ignore_files.local)
            .chain(&ignore_files.configuration)
        {
            self.exact(path)?;
        }
        Ok(())
    }

    fn push(&mut self, dependency: Watch) {
        if !self.dependencies.contains(&dependency) {
            self.dependencies.push(dependency);
        }
    }
}
