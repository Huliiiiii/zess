use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zess_platform::{NativeFileSystem, SystemProcessRunner};
use zess_watcher::{WatchBackend, WatchEvent, WatchEventKind, WatchHandle};

use super::{NativeServices, Observation, QueryPoll, QueryRequest, QueryResult, QueryTask};
use zess_git::GitStatusRevision;

mod comparisons;
mod diffs;
mod filesystem;
mod git_queries;
mod git_status;
mod observations;
mod search;

struct QuietWatch;

impl WatchHandle for QuietWatch {
    fn watch(&mut self, _path: &Path, _recursive: bool) -> anyhow::Result<()> {
        Ok(())
    }

    fn unwatch(&mut self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}

impl WatchBackend for QuietWatch {
    fn create(
        &self,
        _callback: Box<dyn Fn(anyhow::Result<WatchEvent>) + Send>,
    ) -> anyhow::Result<Box<dyn WatchHandle>> {
        Ok(Box::new(Self))
    }
}

struct ManualWatch {
    paths: HashMap<PathBuf, bool>,
    callback: Box<dyn Fn(anyhow::Result<WatchEvent>) + Send>,
}

struct ManualHandle(Arc<Mutex<ManualWatch>>);

impl WatchHandle for ManualHandle {
    fn watch(&mut self, path: &Path, recursive: bool) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .paths
            .insert(path.to_owned(), recursive);
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> anyhow::Result<()> {
        self.0.lock().unwrap().paths.remove(path);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct ManualWatches(Mutex<Weak<Mutex<ManualWatch>>>);

impl ManualWatches {
    pub(crate) fn emit(&self, event: WatchEvent) {
        let handle = self.0.lock().unwrap().upgrade().unwrap();
        let watch = handle.lock().unwrap();
        for path in &event.paths {
            let covered = watch.paths.iter().any(|(root, &recursive)| {
                path == root
                    || path.parent() == Some(root.as_path())
                    || recursive && path.starts_with(root)
            });
            assert!(covered, "no active watch covers {}", path.display());
        }
        (watch.callback)(Ok(event));
    }

    pub(crate) fn file_event(&self, path: PathBuf, kind: WatchEventKind) {
        self.emit(WatchEvent {
            paths: vec![path],
            kind,
            rescan: false,
        });
    }
}

impl WatchBackend for ManualWatches {
    fn create(
        &self,
        callback: Box<dyn Fn(anyhow::Result<WatchEvent>) + Send>,
    ) -> anyhow::Result<Box<dyn WatchHandle>> {
        let watch = Arc::new(Mutex::new(ManualWatch {
            paths: HashMap::new(),
            callback,
        }));
        *self.0.lock().unwrap() = Arc::downgrade(&watch);
        Ok(Box::new(ManualHandle(watch)))
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "zess-services-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn services(&self) -> NativeServices {
        NativeServices::new(&self.0).unwrap()
    }

    fn services_without_watch_events(&self) -> NativeServices {
        NativeServices::with_backends(
            &self.0,
            Arc::new(NativeFileSystem),
            Arc::new(SystemProcessRunner),
            Arc::new(QuietWatch),
        )
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn names(result: &Value) -> Vec<&str> {
    result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

fn hunk_lines(patch: &str) -> Vec<&str> {
    patch
        .lines()
        .skip_while(|line| !line.starts_with("@@ "))
        .collect()
}

const TIMEOUT: Duration = Duration::from_secs(5);

struct ReadProbe {
    reads: Arc<AtomicUsize>,
    entered: Receiver<String>,
    resumed: Receiver<()>,
    release: Option<Sender<()>>,
    blocked_reads: usize,
}

impl ReadProbe {
    fn install(services: &mut NativeServices, blocked_reads: usize) -> Self {
        let reads = Arc::new(AtomicUsize::new(0));
        let (entered_sender, entered) = mpsc::channel();
        let (resumed_sender, resumed) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let count = reads.clone();
        services.workspace.read_hook = Some(Arc::new(move |path| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            let _ = entered_sender.send(path.to_owned());
            if index < blocked_reads {
                wait.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
                let _ = resumed_sender.send(());
            }
        }));
        Self {
            reads,
            entered,
            resumed,
            release: Some(release),
            blocked_reads,
        }
    }

    fn wait_for_read(&self, services: &mut NativeServices, handle: u64) -> String {
        self.wait_for_read_with(|| {
            let result = services.call("job.poll", &json!({"handle": handle}));
            assert_eq!(result["status"], "pending", "{result}");
        })
    }

    fn wait_for_task(&self, services: &mut NativeServices, task: &mut QueryTask) -> String {
        self.wait_for_read_with(|| match services.poll_query(task).unwrap() {
            QueryPoll::Pending => {}
            QueryPoll::Ready(result) => panic!("read did not block: {result:?}"),
        })
    }

    fn wait_for_read_with(&self, mut poll: impl FnMut()) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.entered.try_recv() {
                Ok(path) => return path,
                Err(mpsc::TryRecvError::Disconnected) => panic!("read hook stopped"),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            poll();
            assert!(Instant::now() < deadline, "read did not start");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn release(&mut self) {
        if let Some(release) = self.release.take() {
            for _ in 0..self.blocked_reads {
                let _ = release.send(());
            }
        }
    }

    fn count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl Drop for ReadProbe {
    fn drop(&mut self) {
        self.release();
    }
}

fn start(services: &mut NativeServices, operation: &str, argument: &Value) -> u64 {
    let result = services.call(
        "job.start",
        &json!({"operation":operation, "argument":argument}),
    );
    result["handle"]
        .as_u64()
        .unwrap_or_else(|| panic!("{result}"))
}

fn ready(services: &mut NativeServices, handle: u64) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let result = services.call("job.poll", &json!({"handle":handle}));
        match result["status"].as_str() {
            Some("ready") => {
                assert!(result["result"]["error"].is_null(), "{result}");
                return result["result"].clone();
            }
            Some("pending") => assert!(Instant::now() < deadline, "job {handle} timed out"),
            _ => panic!("unexpected job result: {result}"),
        }
        thread::yield_now();
    }
}

fn ready_query(services: &mut NativeServices, task: &mut QueryTask) -> QueryResult {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match services.poll_query(task).unwrap() {
            QueryPoll::Ready(result) => return result.unwrap(),
            QueryPoll::Pending => {
                assert!(Instant::now() < deadline, "query timed out");
            }
        }
        thread::yield_now();
    }
}

fn staged_text(
    services: &mut NativeServices,
    path: &str,
    original_path: Option<String>,
) -> (String, String) {
    let target = zess_git::DiffTarget {
        path: path.into(),
        original_path,
    };
    let mut task = services
        .start_query(QueryRequest::StagedDocument { target })
        .unwrap();
    let QueryResult::StagedDocument(zess_git::ComparisonContent::Text(diff)) =
        ready_query(services, &mut task)
    else {
        panic!("expected a staged comparison");
    };
    (diff.original, diff.staged)
}

fn ready_status(services: &mut NativeServices, mut task: QueryTask) -> (GitStatusRevision, Value) {
    let result = ready_query(services, &mut task);
    let QueryResult::Status { snapshot, .. } = &result else {
        panic!("expected a Git status result, received {result:?}");
    };
    (snapshot.scan, serde_json::to_value(result).unwrap())
}

fn ready_native_value(services: &mut NativeServices, mut task: QueryTask) -> Value {
    serde_json::to_value(ready_query(services, &mut task)).unwrap()
}

fn observe(services: &mut NativeServices, operation: &str, argument: &Value) -> Observation {
    let mut observation = services.observe(operation, argument).unwrap();
    let query = services
        .acquire_key(crate::script_query::watch(operation, argument).unwrap())
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !matches!(query.registration().ready(), Ok(true)) {
        services.poll_changes().unwrap();
        assert!(
            Instant::now() < deadline,
            "watch registration did not finish"
        );
        thread::sleep(Duration::from_millis(1));
    }
    observation.changed();
    observation.acknowledge();
    observation
}

fn wait_for_change_before(
    services: &mut NativeServices,
    observation: &mut Observation,
    deadline: Instant,
) {
    while !observation.changed() {
        services.poll_changes().unwrap();
        assert!(Instant::now() < deadline, "filesystem change timed out");
        thread::sleep(Duration::from_millis(5));
    }
    observation.acknowledge();
}

pub(crate) fn wait_for_change(services: &mut NativeServices, observation: &mut Observation) {
    wait_for_change_before(services, observation, Instant::now() + TIMEOUT);
}

fn wait_for_query_result(
    services: &mut NativeServices,
    observation: &mut Observation,
    read: impl Fn(&mut NativeServices) -> Value,
    expected: impl Fn(&Value) -> bool,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        wait_for_change_before(services, observation, deadline);
        let result = read(services);
        if expected(&result) {
            return;
        }
        // A notification can still be from the preceding operation.
        assert!(Instant::now() < deadline, "query stayed stale: {result}");
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
