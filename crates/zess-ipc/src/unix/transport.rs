use std::{
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    time::Duration,
};

use anyhow::{Context, Result};

use crate::{SocketPath, path::SocketIdentity};

use super::Interest;

pub struct Stream(pub(crate) UnixStream);

impl Stream {
    pub fn connect(socket: &SocketPath) -> io::Result<Self> {
        UnixStream::connect(socket.as_path()).map(Self)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.set_nonblocking(nonblocking)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }

    pub(super) fn read_for_events(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut descriptor = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the descriptor belongs to this stream and outlives the call.
        if unsafe { libc::poll(&raw mut descriptor, 1, -1) } < 0 {
            return Err(io::Error::last_os_error());
        }
        (&self.0).read(buffer)
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub struct Listener {
    inner: UnixListener,
    socket: SocketPath,
    identity: SocketIdentity,
}

impl Listener {
    pub fn bind(socket: &SocketPath) -> Result<Self> {
        socket.remove_stale()?;
        let listener = UnixListener::bind(socket.as_path())
            .with_context(|| format!("bind {}", socket.display()))?;
        let identity = socket.identity().context("identify newly bound socket")?;
        let listener = Self {
            inner: listener,
            socket: socket.clone(),
            identity,
        };
        fs::set_permissions(socket.as_path(), fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.inner.set_nonblocking(nonblocking)
    }

    pub fn accept(&self) -> io::Result<Stream> {
        self.inner.accept().map(|(stream, _)| Stream(stream))
    }

    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Stream> {
        let mut descriptor = libc::pollfd {
            fd: self.inner.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: the descriptor belongs to this listener and outlives the call.
        match unsafe { libc::poll(&raw mut descriptor, 1, millis) } {
            -1 => Err(io::Error::last_os_error()),
            0 => Err(io::ErrorKind::TimedOut.into()),
            _ => self.accept(),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.socket.remove_if_same(&self.identity);
    }
}

pub(super) fn wait<'a>(
    listener: Option<&Listener>,
    streams: impl Iterator<Item = (&'a Stream, Interest)>,
    timeout: Duration,
) -> io::Result<()> {
    let mut descriptors = Vec::new();
    if let Some(listener) = listener {
        descriptors.push(libc::pollfd {
            fd: listener.inner.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    for (stream, interest) in streams {
        let mut events = 0;
        if interest.readable {
            events |= libc::POLLIN;
        }
        if interest.writable {
            events |= libc::POLLOUT;
        }
        if events != 0 {
            descriptors.push(libc::pollfd {
                fd: stream.0.as_raw_fd(),
                events,
                revents: 0,
            });
        }
    }
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: the vector contains initialized pollfds for live borrowed descriptors.
    if unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, millis) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}
