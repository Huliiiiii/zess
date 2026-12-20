mod cancellation;
mod discovery;
mod protocol;
#[cfg(target_os = "linux")]
mod replacement;
mod restart;
mod workspace;

use std::{
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use zess::server;
use zess_ipc::platform::{
    DaemonControl, DaemonHandle, DaemonSpec, NativeDaemonControl, ProcessStop, ProcessWait,
};
use zess_ipc::{Listener, LocalIpc, NativeLocalIpc, ServerId, SocketPath, Stream, framing};
use zess_platform::{
    CancellationToken, HostInfo, NativeFileSystem, NativePlatform, Platform, UserDirs,
};
use zess_protocol::{
    ClientMessage, PROTOCOL_VERSION, ProtocolMismatch, ServerMessage, VersionInfo,
};

struct ScopedIpc {
    endpoint: SocketPath,
    stale: SocketPath,
    log: PathBuf,
}

impl LocalIpc for ScopedIpc {
    fn prepare(&self, endpoint: &SocketPath) -> Result<()> {
        NativeLocalIpc.prepare(endpoint)
    }

    fn connect(&self, endpoint: &SocketPath) -> io::Result<Stream> {
        NativeLocalIpc.connect(endpoint)
    }

    fn bind(&self, endpoint: &SocketPath) -> Result<Listener> {
        NativeLocalIpc.bind(endpoint)
    }

    fn discover(&self) -> Result<Vec<SocketPath>> {
        Ok(vec![self.endpoint.clone(), self.stale.clone()])
    }

    fn by_id(&self, id: ServerId) -> Result<SocketPath> {
        Ok(SocketPath::from(
            self.endpoint.as_path().with_file_name(format!("{id}.sock")),
        ))
    }

    fn for_workspace(&self, _: &Path) -> Result<SocketPath> {
        Ok(self.endpoint.clone())
    }

    fn log_path(&self, _: &SocketPath) -> PathBuf {
        self.log.clone()
    }
}

struct TestHost(PathBuf);

impl Platform for TestHost {
    fn host_info(&self) -> HostInfo {
        NativePlatform.host_info()
    }

    fn user_dirs(&self) -> Result<UserDirs> {
        NativePlatform.user_dirs()
    }

    fn current_dir(&self) -> io::Result<PathBuf> {
        Ok(self.0.clone())
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(env!("CARGO_BIN_EXE_zess")))
    }

    fn absolute_path(&self, path: &Path) -> io::Result<PathBuf> {
        NativePlatform.absolute_path(path)
    }

    fn process_id(&self) -> u32 {
        NativePlatform.process_id()
    }

    fn system_time(&self) -> std::time::SystemTime {
        NativePlatform.system_time()
    }
}

struct TestDaemons {
    log: PathBuf,
    spawns: AtomicUsize,
    stops: Arc<AtomicUsize>,
    reject_watch: AtomicBool,
    cancel_after_spawn: std::sync::Mutex<Option<(CancellationToken, std::sync::mpsc::Sender<u32>)>>,
    fixture_exit: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

impl TestDaemons {
    fn check_watch(&self) -> Result<()> {
        if self.reject_watch.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process watch unavailable",
            )
            .into());
        }
        Ok(())
    }
}

struct TestStopPeer {
    target: Box<dyn ProcessStop>,
    stops: Arc<AtomicUsize>,
    fixture_exit: Option<mpsc::Receiver<()>>,
}

impl ProcessWait for TestStopPeer {
    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        if let Some(exit) = &self.fixture_exit {
            return match exit.recv_timeout(timeout) {
                Ok(()) => Ok(true),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
            };
        }
        self.target.wait(timeout)
    }
}

impl ProcessStop for TestStopPeer {
    fn is_peer(&self, stream: &Stream) -> Result<bool> {
        self.target.is_peer(stream)
    }

    fn terminate(&self) -> Result<()> {
        assert!(
            self.fixture_exit.is_none(),
            "the test process serves the fixture endpoint"
        );
        self.stops.fetch_add(1, Ordering::Relaxed);
        self.target.terminate()
    }
}

impl DaemonControl for TestDaemons {
    fn watch(&self, stream: &Stream) -> Result<Box<dyn ProcessWait>> {
        self.check_watch()?;
        NativeDaemonControl.watch(stream)
    }

    fn connect_for_stop(
        &self,
        ipc: &dyn LocalIpc,
        endpoint: &SocketPath,
    ) -> Result<(Stream, Box<dyn ProcessStop>)> {
        self.check_watch()?;
        let (stream, target) = NativeDaemonControl.connect_for_stop(ipc, endpoint)?;
        Ok((
            stream,
            Box::new(TestStopPeer {
                target,
                stops: self.stops.clone(),
                fixture_exit: self.fixture_exit.lock().unwrap().take(),
            }),
        ))
    }

    fn spawn(&self, specification: &DaemonSpec) -> Result<DaemonHandle> {
        self.spawns.fetch_add(1, Ordering::Relaxed);
        let daemon = NativeDaemonControl.spawn(specification)?;
        let cancellation = self.cancel_after_spawn.lock().unwrap().take();
        if let Some((token, pid)) = cancellation {
            token.cancel();
            pid.send(daemon.id()).unwrap();
        }
        Ok(daemon)
    }
}

struct Server {
    root: tempfile::TempDir,
    manager: server::SessionManager,
    daemons: Arc<TestDaemons>,
    endpoint: SocketPath,
    workspace: PathBuf,
    config: PathBuf,
}

impl Server {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let config = root.path().join("init.w");
        std::fs::write(&config, "").unwrap();
        let endpoint = SocketPath::from(root.path().join("0123456789abcdef.sock"));
        let daemons = Arc::new(TestDaemons {
            log: root.path().join("server.log"),
            spawns: AtomicUsize::new(0),
            stops: Arc::default(),
            reject_watch: AtomicBool::new(false),
            cancel_after_spawn: Mutex::default(),
            fixture_exit: Mutex::default(),
        });
        let ipc = Arc::new(ScopedIpc {
            endpoint: endpoint.clone(),
            stale: SocketPath::from(root.path().join("unreachable.sock")),
            log: daemons.log.clone(),
        });
        let manager = server::SessionManager::new(
            Arc::new(NativeFileSystem),
            ipc,
            daemons.clone(),
            Arc::new(TestHost(root.path().to_owned())),
        );
        Self {
            root,
            manager,
            daemons,
            endpoint,
            workspace,
            config,
        }
    }

    fn start(&self) -> server::SessionInfo {
        self.manager
            .create(&self.workspace, Some(&self.config), &[], None)
            .unwrap_or_else(|error| {
                panic!(
                    "{error:#}\n{}",
                    std::fs::read_to_string(&self.daemons.log).unwrap_or_default()
                )
            })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.manager.inspect(&self.endpoint).is_ok() {
            let _ = self.manager.stop(&self.endpoint, true);
            let deadline = Instant::now() + Duration::from_secs(3);
            while self.endpoint.is_present().unwrap_or(false) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn wait_for_endpoint_removal(endpoint: &SocketPath) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while endpoint.is_present().unwrap() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}
