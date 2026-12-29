use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use zess_platform::{FileSystem, NativeFileSystem, ProcessRunner, SystemProcessRunner};
use zess_watcher::{NativeWatchBackend, WatchBackend};

mod comparison_cache;
mod file_watch;
mod filesystem;
mod fs_cache;
mod git_colors;
mod mutations;
pub use mutations::{FileMutationTask, GitCommandTask, GitWrite};
mod patches;
pub use patches::{DocumentStageTask, PatchTask};
mod project_symbols;
pub use project_symbols::{
    ProjectSymbolSource, ProjectSymbolTask, ScannedSymbol, SymbolSourceText, SymbolValidationTask,
};
mod query;
mod results;
pub use results::{LiveDocument, ResolvedPage, ResultDocumentTask, ResultSource};
mod review;
pub use query::{ComparisonFile, FileRead, IndexDocument, QueryPoll, QueryRequest, QueryResult};
pub use review::{ReviewLocation, ReviewSourceTask};
pub use zess_plugin::{SearchCursor, SearchMatch};
mod jobs;
mod script_jobs;
mod script_query;
mod search;
pub use script_jobs::ScriptJobs;
mod watcher;
mod workspace;

use comparison_cache::ComparisonCache;
pub use filesystem::{AppliedOperations, DirectoryEntry, DirectoryEntryKind, FileOperation};
use fs_cache::FsCache;
use jobs::{Cancellation, Job, JobScheduler};
pub use watcher::Observation;
use watcher::{Queries, Query, QueryKey, Registration};
use workspace::Workspace;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
enum QueryDrop {
    Cancel,
    CancelScriptJob,
    ReleaseFilesystemRead,
}

type DroppedQueries = Mutex<Vec<(u64, QueryDrop)>>;

/// A query consumer. Dropping it queues cleanup without borrowing the service.
#[derive(Debug)]
pub struct QueryTask {
    id: Option<u64>,
    drops: Weak<DroppedQueries>,
    on_drop: QueryDrop,
}

impl Drop for QueryTask {
    fn drop(&mut self) {
        if let Some(id) = self.id
            && let Some(drops) = self.drops.upgrade()
        {
            drops.lock().unwrap().push((id, self.on_drop));
        }
    }
}

pub struct GitDiscoveryTask(Job<Result<bool>>);

impl GitDiscoveryTask {
    pub fn poll(&self) -> Option<Result<bool>> {
        match self.0.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("Git repository discovery stopped")))
            }
        }
    }
}

impl Drop for GitDiscoveryTask {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct NativeServices {
    workspace: Workspace,
    git_worktree: Option<Arc<zess_git::GitWorktreeSnapshot>>,
    git_comparison_changes: std::collections::BTreeMap<String, zess_git::GitStatusRevision>,
    git_write_counts: Option<(QueryTask, zess_git::GitStatusRevision)>,
    comparisons: ComparisonCache,
    filesystem: FsCache,
    queries: Queries,
    next_handle: u64,
    jobs: HashMap<u64, BackgroundJob>,
    query_drops: Arc<DroppedQueries>,
    scheduler: Option<JobScheduler>,
    #[cfg(test)]
    script_jobs: ScriptJobs,
}

impl NativeServices {
    pub fn new(root: &Path) -> Result<Self> {
        Self::with_backends(
            root,
            Arc::new(NativeFileSystem),
            Arc::new(SystemProcessRunner),
            Arc::new(NativeWatchBackend),
        )
    }

    pub fn with_backends(
        root: &Path,
        filesystem: Arc<dyn FileSystem>,
        processes: Arc<dyn ProcessRunner>,
        watches: Arc<dyn WatchBackend>,
    ) -> Result<Self> {
        let git_queries = Arc::new(zess_git::NativeGitQueries::new(filesystem.clone()));
        Self::with_git_queries(root, filesystem, processes, watches, git_queries)
    }

    pub fn with_git_queries(
        root: &Path,
        filesystem: Arc<dyn FileSystem>,
        processes: Arc<dyn ProcessRunner>,
        watches: Arc<dyn WatchBackend>,
        git_queries: Arc<dyn zess_git::GitQueries>,
    ) -> Result<Self> {
        let root = filesystem
            .canonicalize(root)
            .with_context(|| format!("cannot open workspace {}", root.display()))?;

        if !filesystem.metadata(&root)?.is_dir() {
            bail!("workspace must be a directory");
        }

        Ok(Self {
            workspace: Workspace {
                root,
                index_writer: Arc::default(),
                index_writes: watcher::IndexWrites::new(filesystem.clone()),
                comparison_revision: Arc::default(),
                filesystem,
                processes,
                git_queries,
                git_colors: Arc::default(),
                #[cfg(test)]
                read_hook: None,
            },
            git_worktree: None,
            git_comparison_changes: BTreeMap::default(),
            git_write_counts: None,
            comparisons: ComparisonCache::default(),
            filesystem: FsCache::default(),
            queries: Queries::new(watches),
            next_handle: 1,
            jobs: HashMap::new(),
            query_drops: Arc::default(),
            scheduler: None,
            #[cfg(test)]
            script_jobs: ScriptJobs::default(),
        })
    }

    pub fn file_system(&self) -> Arc<dyn FileSystem> {
        self.workspace.filesystem.clone()
    }

    pub fn process_runner(&self) -> Arc<dyn ProcessRunner> {
        self.workspace.processes.clone()
    }

    pub fn start_git_discovery(&mut self) -> Result<GitDiscoveryTask> {
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let task = self
            .scheduler
            .as_ref()
            .unwrap()
            .start_task(|workspace, _| {
                Ok(workspace.git_queries.discover(&workspace.root)?.is_some())
            })?
            .context("background workers are busy")?;
        Ok(GitDiscoveryTask(task))
    }

    pub fn git_styles(&self) -> HashMap<String, zess_ui::TextStyle> {
        self.workspace.git_colors.lock().unwrap().palette()
    }

    pub const fn git_worktree(&self) -> Option<&Arc<zess_git::GitWorktreeSnapshot>> {
        self.git_worktree.as_ref()
    }

    pub fn git_worktree_delta(
        &self,
        snapshot: &zess_git::GitWorktreeSnapshot,
        base: &zess_git::GitWorktreeSnapshot,
    ) -> Option<zess_git::GitWorktreeDelta> {
        use std::ops::{Bound, RangeBounds};

        let mut delta = snapshot.delta_from(base)?;
        let revisions = (Bound::Excluded(delta.base), Bound::Included(delta.scan));
        delta.changed_comparisons.extend(
            self.git_comparison_changes
                .iter()
                .filter(|(_, scan)| revisions.contains(*scan))
                .map(|(path, _)| path.clone()),
        );
        Some(delta)
    }

    pub fn observe_git_worktree(&mut self, snapshot: &zess_git::GitWorktreeSnapshot) {
        use zess_git::GitLineCountPhase::Pending;

        if self.git_worktree.as_ref().is_none_or(|current| {
            current.scan < snapshot.scan
                || (current.scan == snapshot.scan
                    && current.line_counts == Pending
                    && snapshot.line_counts != Pending)
        }) {
            self.git_worktree = Some(Arc::new(snapshot.clone()));
        }
    }

    pub fn observe_git_write(
        &mut self,
        snapshot: &mut zess_git::GitWorktreeSnapshot,
        affected: Option<&[String]>,
    ) -> Result<Option<Arc<zess_git::GitWorktreeSnapshot>>> {
        self.workspace.invalidate_comparisons();
        let previous = self.git_worktree.clone();
        if let Some(affected) = affected {
            for path in affected {
                let revision = self
                    .git_comparison_changes
                    .entry(path.clone())
                    .or_insert(snapshot.scan);
                *revision = (*revision).max(snapshot.scan);
            }
        }
        if let Some(previous) = &previous
            && previous.scope() == snapshot.scope()
        {
            let entries = previous
                .entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry))
                .collect::<HashMap<_, _>>();
            for entry in &mut snapshot.entries {
                if !affected.is_some_and(|paths| paths.contains(&entry.path))
                    && let Some(old) = entries.get(entry.path.as_str())
                    && old.same_worktree_change(entry)
                {
                    entry.line_stats = old.line_stats;
                }
            }
        }
        self.observe_git_worktree(snapshot);
        let Some(current) = self
            .git_worktree
            .as_ref()
            .filter(|current| current.scan == snapshot.scan)
            .cloned()
        else {
            return Ok(previous);
        };
        match self.start_query(QueryRequest::StatusCounts { snapshot: current }) {
            Ok(handle) => {
                self.git_write_counts = Some((handle, snapshot.scan));
                Ok(previous)
            }
            Err(error) => {
                snapshot.line_counts = zess_git::GitLineCountPhase::Failed;
                self.observe_git_worktree(snapshot);
                Err(error).context("queue Git line counts after writing")
            }
        }
    }

    pub fn root(&self) -> &std::path::Path {
        &self.workspace.root
    }

    pub const fn fs_revision(&self) -> u64 {
        self.filesystem.revision()
    }

    pub fn invalidate_fs(&mut self) {
        self.filesystem.invalidate();
        self.workspace.invalidate_comparisons();
    }

    /// Returns a current List/Preview snapshot without I/O or scheduling.
    /// Other requests and snapshots without live, current watches return None.
    /// Result conversion copies text and directory entries.
    pub fn cached_query(&mut self, request: &QueryRequest) -> Result<Option<QueryResult>> {
        self.drain_query_drops();
        self.filesystem.cached_query(request)
    }

    pub fn poll_changes(&mut self) -> Result<()> {
        self.drain_query_drops();
        let Some(scheduler) = &self.scheduler else {
            return Ok(());
        };
        let (changed, result) = self.queries.poll(scheduler);
        for key in changed {
            self.comparisons.invalidate(&key);
            if let QueryKey::Filesystem(path) = key {
                self.filesystem.invalidate_path(&path);
            }
        }
        self.filesystem.pump_completed();
        self.filesystem.remove_unused_entries();
        result?;
        if let Some((mut task, scan)) = self.git_write_counts.take() {
            if self
                .git_worktree
                .as_ref()
                .is_some_and(|snapshot| snapshot.scan > scan)
            {
                return Ok(());
            }
            let result = match self.poll_query(&mut task) {
                Ok(QueryPoll::Pending) => {
                    self.git_write_counts = Some((task, scan));
                    return Ok(());
                }
                Ok(QueryPoll::Ready(result)) => result,
                Err(error) => Err(error),
            };
            if result.is_err()
                && let Some(snapshot) = &mut self.git_worktree
                && snapshot.scan == scan
            {
                Arc::make_mut(snapshot).line_counts = zess_git::GitLineCountPhase::Failed;
            }
            let QueryResult::Status {
                line_count_error, ..
            } = result?
            else {
                anyhow::bail!("Git line count query returned another kind of result");
            };
            if let Some(error) = line_count_error {
                return Err(error);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn observe(&mut self, operation: &str, args: &Value) -> Result<Observation> {
        self.observe_query(&zess_plugin::QueryWatch::Script {
            operation: operation.into(),
            argument: args.clone(),
        })
    }

    pub fn observe_query(&mut self, watch: &zess_plugin::QueryWatch) -> Result<Observation> {
        Ok(Observation::new(
            self.acquire_key(QueryKey::from_watch(watch)?)?,
        ))
    }

    fn acquire_query(&mut self, request: &QueryRequest) -> Result<Arc<Query>> {
        let key = QueryKey::from_request(request)?;
        self.acquire_key(key)
    }

    fn acquire_key(&mut self, key: QueryKey) -> Result<Arc<Query>> {
        self.drain_query_drops();
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let (query, fresh) = self.queries.acquire(key, self.scheduler.as_ref().unwrap());
        if fresh && let QueryKey::Filesystem(path) = &query.key {
            self.filesystem.invalidate_path(path);
        }
        Ok(query)
    }

    fn wait_for_registration(&mut self, query: &Query) -> Result<()> {
        let registration = query.registration();
        loop {
            self.queries.advance(self.scheduler.as_ref().unwrap());
            match registration.ready() {
                Ok(true) => return Ok(()),
                Ok(false) => std::thread::sleep(std::time::Duration::from_millis(1)),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn refresh_query(&mut self, query: &Arc<Query>) {
        let scheduler = self.scheduler.as_ref().unwrap();
        self.queries.advance(scheduler);
        if self.queries.refresh(query) {
            if let QueryKey::Filesystem(path) = &query.key {
                self.filesystem.invalidate_path(path);
            }
            self.queries.advance(scheduler);
        }
    }

    fn read_filesystem(&mut self, request: &QueryRequest, refresh: bool) -> Result<QueryResult> {
        let query = self.acquire_query(request)?;
        let QueryKey::Filesystem(path) = &query.key else {
            unreachable!()
        };
        let path = path.clone();
        if refresh {
            self.wait_for_registration(&query)?;
            self.invalidate_fs();
        }

        let result = loop {
            self.refresh_query(&query);
            let registration = query.registration();
            match registration.ready() {
                Err(error) => break Err(error.into()),
                Ok(true) if query.cache_is_current(&registration) => {
                    match self.filesystem.read(&self.workspace, request, &query) {
                        Ok(Some(result)) => break Ok(result),
                        Err(error) => break Err(error),
                        Ok(None) => {}
                    }
                }
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        };
        drop(query);
        self.filesystem.remove_unused_entry(&path);
        result
    }

    pub fn cancel_jobs(&mut self) {
        self.git_write_counts = None;
        self.drain_query_drops();
        self.filesystem.cancel_all();
        self.comparisons.cancel_all();
        for (_, job) in self.jobs.drain() {
            job.cancel();
        }
    }

    pub fn validate_file_operations(&self, operations: &[FileOperation]) -> Result<()> {
        self.workspace.validate_operations(operations)
    }

    pub fn apply_file_operations(
        &mut self,
        operations: &[FileOperation],
    ) -> Result<AppliedOperations> {
        self.validate_file_operations(operations)?;
        let mut applied = Vec::new();
        for (index, operation) in operations.iter().enumerate() {
            if let Err(error) = self.workspace.apply_operation(operation) {
                self.invalidate_fs();
                return Ok(AppliedOperations {
                    applied,
                    remaining: operations[index..].to_vec(),
                    error: Some(error),
                });
            }
            applied.push(operation.clone());
        }
        self.invalidate_fs();
        Ok(AppliedOperations {
            applied,
            remaining: Vec::new(),
            error: None,
        })
    }

    pub fn start_query(&mut self, request: QueryRequest) -> Result<QueryTask> {
        self.drain_query_drops();
        let id = self.allocate_handle();
        self.start_query_with_handle(request, id, QueryDrop::Cancel)
    }

    /// Releases the consumer of a filesystem read, allowing an enqueued read to fill the cache.
    pub fn start_retained_filesystem_read(&mut self, request: QueryRequest) -> Result<QueryTask> {
        anyhow::ensure!(
            matches!(
                request,
                QueryRequest::List { .. } | QueryRequest::Preview { .. }
            ),
            "not a filesystem query"
        );
        self.drain_query_drops();
        let id = self.allocate_handle();
        self.start_query_with_handle(request, id, QueryDrop::ReleaseFilesystemRead)
    }

    const fn allocate_handle(&mut self) -> u64 {
        let id = self.next_handle;
        self.next_handle += 1;
        id
    }

    fn start_query_with_handle(
        &mut self,
        request: QueryRequest,
        handle: u64,
        on_drop: QueryDrop,
    ) -> Result<QueryTask> {
        if self.scheduler.is_none() {
            self.scheduler = Some(JobScheduler::new(&self.workspace)?);
        }
        let query = self.acquire_query(&request)?;
        self.refresh_query(&query);
        if matches!(
            request,
            QueryRequest::List { .. } | QueryRequest::Preview { .. }
        ) {
            let scheduler = self.scheduler.as_ref().unwrap();
            self.filesystem.start(&request, handle, scheduler, query)?;
        } else {
            let registration = query.registration();
            let job = BackgroundJob {
                state: BackgroundState::WaitingRegistration { registration },
                request,
                query,
            };
            if job.request.is_comparison() {
                self.comparisons.start(handle, job);
            } else {
                self.jobs.insert(handle, job);
            }
        }
        Ok(QueryTask {
            id: Some(handle),
            drops: Arc::downgrade(&self.query_drops),
            on_drop,
        })
    }

    pub fn poll_query(&mut self, task: &mut QueryTask) -> Result<QueryPoll> {
        self.drain_query_drops();
        let handle = task.id.context("job was already consumed")?;
        anyhow::ensure!(
            task.drops.as_ptr() == Arc::as_ptr(&self.query_drops),
            "query belongs to another service"
        );
        let result = self.poll_query_handle(handle);
        if !matches!(result, Ok(QueryPoll::Pending)) {
            task.id = None;
        }
        result
    }

    fn poll_query_handle(&mut self, handle: u64) -> Result<QueryPoll> {
        if let Some(query) = self.comparisons.query(handle) {
            let query = match query {
                Ok(query) => query,
                Err(error) => return Ok(QueryPoll::Ready(Err(error.into()))),
            };
            self.refresh_query(&query);
            return self.comparisons.poll(
                handle,
                &query.key,
                self.scheduler.as_ref().unwrap(),
                &self.workspace.comparison_revision,
            );
        }
        if let Some(query) = self.filesystem.query(handle) {
            self.refresh_query(&query);
            drop(query);
            let scheduler = self.scheduler.as_ref().unwrap();
            return Ok(self.filesystem.poll(handle, scheduler));
        }
        let query = self
            .jobs
            .get(&handle)
            .context("unknown or completed job handle")?
            .query
            .clone();
        self.refresh_query(&query);
        let state = self.jobs.get_mut(&handle).unwrap();
        let scheduler = self.scheduler.as_ref().unwrap();
        match state.poll(scheduler) {
            Ok(QueryPoll::Pending) => Ok(QueryPoll::Pending),
            result => {
                self.jobs.remove(&handle);
                if let Ok(QueryPoll::Ready(Ok(QueryResult::Status { snapshot, .. }))) = &result {
                    self.observe_git_worktree(snapshot);
                }
                result
            }
        }
    }

    pub fn status_progress(
        &mut self,
        task: &QueryTask,
    ) -> Result<Option<zess_git::GitWorktreeSnapshot>> {
        self.drain_query_drops();
        let Some(handle) = task.id else {
            return Ok(None);
        };
        anyhow::ensure!(
            task.drops.as_ptr() == Arc::as_ptr(&self.query_drops),
            "query belongs to another service"
        );
        let state = self
            .jobs
            .get_mut(&handle)
            .context("unknown or completed job handle")?;
        let BackgroundState::Running {
            registration,
            revision,
            status_progress,
            ..
        } = &state.state
        else {
            return Ok(None);
        };
        if *revision != state.query.revision() || !state.query.cache_is_current(registration) {
            return Ok(None);
        }
        let Some(progress) = status_progress else {
            return Ok(None);
        };
        match progress.try_recv() {
            Ok(progress) => {
                self.observe_git_worktree(&progress);
                Ok(Some(progress))
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => Ok(None),
        }
    }

    fn cancel_query_handle(&mut self, handle: u64) {
        self.filesystem.cancel(handle);
        self.comparisons.cancel(handle);
        if let Some(job) = self.jobs.remove(&handle) {
            job.cancel();
        }
    }

    fn drain_query_drops(&mut self) {
        let dropped = std::mem::take(&mut *self.query_drops.lock().unwrap());
        for (handle, action) in dropped {
            match action {
                QueryDrop::Cancel => self.cancel_query_handle(handle),
                QueryDrop::CancelScriptJob => {
                    self.allocate_handle();
                    self.cancel_query_handle(handle);
                }
                QueryDrop::ReleaseFilesystemRead => self.filesystem.release(handle),
            }
        }
    }

    pub fn call_script(&mut self, jobs: &mut ScriptJobs, operation: &str, args: &Value) -> Value {
        self.drain_query_drops();
        let result = match operation {
            "job.start" => jobs.start(self, args),
            "job.poll" => jobs.poll(self, args),
            "job.cancel" => jobs.cancel(self, args),
            _ => self.dispatch(operation, args),
        };
        match result {
            Ok(value) => value,
            Err(error) => json!({"error": format!("{error:#}")}),
        }
    }

    #[cfg(test)]
    fn call(&mut self, operation: &str, args: &Value) -> Value {
        let mut jobs = std::mem::take(&mut self.script_jobs);
        let result = self.call_script(&mut jobs, operation, args);
        self.script_jobs = jobs;
        result
    }

    fn dispatch(&mut self, operation: &str, args: &Value) -> Result<Value> {
        let handle = self.allocate_handle();

        match operation {
            "service.stats" => Ok(json!({
                "calls": handle,
                "next_handle": self.next_handle,
                "cached_paths": self.filesystem.len(),
                "jobs": self.jobs.len() + self.filesystem.jobs() + self.comparisons.jobs(),
                "observed_queries": self.queries.len(),
                "watched_paths": self.queries.watched_paths()
            })),
            "fs.list" | "fs.preview" => {
                let request = script_query::read(operation, args)?;
                self.read_filesystem(&request, args["refresh"] == true)
                    .and_then(|result| result.into_value(handle))
            }
            "fs.invalidate" => {
                self.invalidate_fs();
                Ok(json!({"revision":self.fs_revision()}))
            }
            "fs.validate" | "fs.apply" => {
                let operations: Vec<FileOperation> =
                    serde_json::from_value(args["operations"].clone())?;
                if operation == "fs.validate" {
                    self.validate_file_operations(&operations)?;
                    Ok(json!({"valid":true}))
                } else {
                    let AppliedOperations {
                        applied,
                        remaining,
                        error,
                    } = self.apply_file_operations(&operations)?;
                    let mut result = json!({"applied": applied, "remaining": remaining});
                    if let Some(error) = error {
                        result["error"] = json!(format!("{error:#}"));
                    }
                    Ok(result)
                }
            }
            "text.read" => {
                let relative = string(args, "path")?;
                let text = self
                    .workspace
                    .filesystem
                    .read_to_string(&self.workspace.path(relative)?)
                    .with_context(|| format!("cannot read UTF-8 file {relative}"))?;

                Ok(json!({"path": relative, "text": text}))
            }
            "git.status" | "git.decorations" | "git.diff" | "git.diff-files" | "git.log"
            | "git.commit-files" | "git.commit-diff" | "git.blob" => {
                let request = script_query::read(operation, args)?;
                let query = self.acquire_query(&request)?;
                self.wait_for_registration(&query)?;
                self.workspace
                    .query(
                        &request,
                        &Cancellation::new(self.workspace.processes.clone()),
                    )
                    .and_then(|result| result.into_value(handle))
            }
            _ => bail!("unknown host operation: {operation}"),
        }
    }
}

struct BackgroundJob {
    request: QueryRequest,
    query: Arc<Query>,
    state: BackgroundState,
}

enum BackgroundState {
    WaitingRegistration {
        registration: Arc<Registration>,
    },
    WaitingQueue {
        registration: Arc<Registration>,
        revision: u64,
    },
    Running {
        registration: Arc<Registration>,
        revision: u64,
        job: Job<Result<QueryResult>>,
        status_progress: Option<std::sync::mpsc::Receiver<zess_git::GitWorktreeSnapshot>>,
    },
}

impl BackgroundState {
    const fn registration(&self) -> &Arc<Registration> {
        match self {
            Self::WaitingRegistration { registration }
            | Self::WaitingQueue { registration, .. }
            | Self::Running { registration, .. } => registration,
        }
    }

    fn cancel(&self) {
        if let Self::Running { job, .. } = self {
            job.cancel();
        }
    }
}

impl BackgroundJob {
    fn poll(&mut self, scheduler: &JobScheduler) -> Result<QueryPoll> {
        // Preserve a failed attempt for its original consumer even when another
        // consumer has already requested a fresh registration.
        if let Err(error) = self.state.registration().ready() {
            self.state.cancel();
            return Ok(QueryPoll::Ready(Err(error.into())));
        }
        let registration = self.query.registration();
        if !Arc::ptr_eq(&registration, self.state.registration()) {
            self.state.cancel();
            if matches!(self.request, QueryRequest::StatusCounts { .. }) {
                self.request = QueryRequest::Status {};
            }
            self.state = BackgroundState::WaitingRegistration { registration };
        }
        if let BackgroundState::WaitingRegistration { registration } = &self.state {
            match registration.ready() {
                Ok(true) => {
                    self.state = BackgroundState::WaitingQueue {
                        registration: registration.clone(),
                        revision: self.query.revision(),
                    };
                }
                Ok(false) => return Ok(QueryPoll::Pending),
                Err(error) => return Ok(QueryPoll::Ready(Err(error.into()))),
            }
        }
        // An observed change may still be waiting for the invalidation throttle.
        if !self.query.cache_is_current(self.state.registration()) {
            return Ok(QueryPoll::Pending);
        }
        match &self.state {
            BackgroundState::WaitingQueue {
                registration,
                revision,
            }
            | BackgroundState::Running {
                registration,
                revision,
                ..
            } if *revision != self.query.revision() => {
                self.state.cancel();
                if matches!(self.request, QueryRequest::StatusCounts { .. }) {
                    self.request = QueryRequest::Status {};
                }
                self.state = BackgroundState::WaitingQueue {
                    registration: registration.clone(),
                    revision: self.query.revision(),
                };
            }
            BackgroundState::WaitingRegistration { .. }
            | BackgroundState::WaitingQueue { .. }
            | BackgroundState::Running { .. } => {}
        }
        if let BackgroundState::WaitingQueue {
            registration,
            revision,
        } = &self.state
        {
            let (sender, status_progress) = if matches!(self.request, QueryRequest::Status {}) {
                let (sender, receiver) = std::sync::mpsc::channel();
                (Some(sender), Some(receiver))
            } else {
                (None, None)
            };
            let Some(job) = scheduler.try_start(self.request.clone(), sender)? else {
                return Ok(QueryPoll::Pending);
            };
            self.state = BackgroundState::Running {
                registration: registration.clone(),
                revision: *revision,
                job,
                status_progress,
            };
        }
        match &self.state {
            BackgroundState::Running { job, .. } => match job.result.try_recv() {
                Ok(result) => Ok(QueryPoll::Ready(result)),
                Err(TryRecvError::Empty) => Ok(QueryPoll::Pending),
                Err(error @ TryRecvError::Disconnected) => {
                    Err(error).context("background service stopped without a result")
                }
            },
            BackgroundState::WaitingRegistration { .. } | BackgroundState::WaitingQueue { .. } => {
                Ok(QueryPoll::Pending)
            }
        }
    }

    fn cancel(self) {
        self.state.cancel();
    }
}

impl Drop for NativeServices {
    fn drop(&mut self) {
        self.cancel_jobs();
    }
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("{key} must be a string"))
}
