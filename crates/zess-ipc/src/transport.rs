use std::{
    io::{self, Cursor, Read},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::Result;

use crate::{ServerId, SocketPath, WakeSignal};

#[cfg(unix)]
#[path = "unix/transport.rs"]
mod backend;
#[cfg(windows)]
#[path = "windows/transport.rs"]
mod backend;

pub use backend::{Listener, Stream};

/// Bounded input queue for a connection whose owner also waits on other events.
pub struct ReadEvents {
    stream: Stream,
    received: Option<Receiver<io::Result<Vec<u8>>>>,
    pending: Cursor<Vec<u8>>,
    blocking: bool,
    worker: Option<JoinHandle<()>>,
}

impl ReadEvents {
    pub fn new(stream: &Stream, wake: Arc<WakeSignal>) -> io::Result<Self> {
        let worker_stream = stream.try_clone()?;
        let stream = stream.try_clone()?;
        let (sender, received) = mpsc::sync_channel(8);
        let worker = thread::Builder::new()
            .name("zess-ipc-reader".into())
            .spawn(move || {
                loop {
                    let mut bytes = vec![0; 8192];
                    let result = match worker_stream.read_for_events(&mut bytes) {
                        Ok(0) => break,
                        Ok(count) => {
                            bytes.truncate(count);
                            Ok(bytes)
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) =>
                        {
                            continue;
                        }
                        Err(error) => Err(error),
                    };
                    let failed = result.is_err();
                    if sender.send(result).is_err() {
                        break;
                    }
                    wake.signal();
                    if failed {
                        break;
                    }
                }
                drop(sender);
                wake.signal();
            })?;
        Ok(Self {
            stream,
            received: Some(received),
            pending: Cursor::default(),
            blocking: false,
            worker: Some(worker),
        })
    }

    /// Transfer the existing reader, including queued bytes, to a worker
    /// that can wait for input instead of polling the readiness signal.
    pub fn into_blocking(mut self) -> Self {
        self.blocking = true;
        self
    }
}

impl Read for ReadEvents {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            let received = self.received.as_ref().unwrap();
            let chunk = if self.blocking {
                let Ok(chunk) = received.recv() else {
                    return Ok(0);
                };
                chunk
            } else {
                match received.try_recv() {
                    Ok(chunk) => chunk,
                    Err(TryRecvError::Empty) => return Err(io::ErrorKind::WouldBlock.into()),
                    Err(TryRecvError::Disconnected) => return Ok(0),
                }
            };
            self.pending = Cursor::new(chunk?);
        }
        self.pending.read(buffer)
    }
}

impl Drop for ReadEvents {
    fn drop(&mut self) {
        self.received.take();
        let _ = self.stream.shutdown(Shutdown::Read);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct Interest {
    pub readable: bool,
    pub writable: bool,
}

/// Waits for session I/O while preserving the caller's work deadline.
#[derive(Default)]
pub struct Readiness {
    #[cfg(windows)]
    wake: Arc<WakeSignal>,
}

impl Readiness {
    pub fn reader(&self, stream: &Stream) -> io::Result<Option<ReadEvents>> {
        #[cfg(unix)]
        {
            let _ = stream;
            Ok(None)
        }
        #[cfg(windows)]
        {
            ReadEvents::new(stream, self.wake.clone()).map(Some)
        }
    }

    pub fn wait<'a>(
        &self,
        listener: Option<&Listener>,
        streams: impl Iterator<Item = (&'a Stream, Interest)>,
        timeout: Duration,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            backend::wait(listener, streams, timeout)
        }
        #[cfg(windows)]
        {
            let _ = (listener, streams);
            self.wake.wait(timeout);
            Ok(())
        }
    }
}

/// A private endpoint whose socket and directory are removed with the listener.
pub struct TemporaryListener {
    listener: Listener,
    endpoint: SocketPath,
    _directory: tempfile::TempDir,
}

impl TemporaryListener {
    pub fn bind() -> Result<Self> {
        let (endpoint, directory) = SocketPath::temporary("zess-ipc-", "editor.sock")?;
        let listener = Listener::bind(&endpoint)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            endpoint,
            _directory: directory,
        })
    }

    pub const fn endpoint(&self) -> &SocketPath {
        &self.endpoint
    }

    pub fn try_accept(&self) -> io::Result<Option<Stream>> {
        match self.listener.accept() {
            Ok(stream) => Ok(Some(stream)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

pub trait LocalIpc: Send + Sync {
    fn discover(&self) -> Result<Vec<SocketPath>> {
        SocketPath::discover()
    }

    fn by_id(&self, id: ServerId) -> Result<SocketPath> {
        SocketPath::by_id(id)
    }

    fn for_workspace(&self, workspace: &Path) -> Result<SocketPath> {
        SocketPath::for_workspace(workspace)
    }

    fn is_present(&self, endpoint: &SocketPath) -> io::Result<bool> {
        endpoint.is_present()
    }

    fn log_path(&self, endpoint: &SocketPath) -> PathBuf {
        endpoint.log_path()
    }

    fn remove_stale(&self, endpoint: &SocketPath) -> Result<()> {
        endpoint.remove_stale()
    }

    fn prepare(&self, endpoint: &SocketPath) -> Result<()>;
    fn connect(&self, endpoint: &SocketPath) -> io::Result<Stream>;
    fn bind(&self, endpoint: &SocketPath) -> Result<Listener>;
}

#[cfg(unix)]
pub struct UnixLocalIpc;
#[cfg(windows)]
pub struct WindowsLocalIpc;

#[cfg(unix)]
pub use UnixLocalIpc as NativeLocalIpc;
#[cfg(windows)]
pub use WindowsLocalIpc as NativeLocalIpc;

impl LocalIpc for NativeLocalIpc {
    fn prepare(&self, endpoint: &SocketPath) -> Result<()> {
        endpoint.prepare_parent()
    }

    fn connect(&self, endpoint: &SocketPath) -> io::Result<Stream> {
        Stream::connect(endpoint)
    }

    fn bind(&self, endpoint: &SocketPath) -> Result<Listener> {
        Listener::bind(endpoint)
    }
}
