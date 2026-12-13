pub mod framing;
pub mod platform;

mod path;
mod transport;
mod wake;

pub use path::{ServerId, SocketPath};
#[cfg(unix)]
pub use transport::UnixLocalIpc;
#[cfg(windows)]
pub use transport::WindowsLocalIpc;
pub use transport::{
    Interest, Listener, LocalIpc, NativeLocalIpc, ReadEvents, Readiness, Stream, TemporaryListener,
};
pub use wake::WakeSignal;

#[cfg(windows)]
mod windows;
