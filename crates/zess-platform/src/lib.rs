#[cfg(windows)]
mod console;
mod filesystem;
mod host;
mod process;
mod watch;

#[cfg(windows)]
pub use console::ConsoleState;
pub use filesystem::{
    DirectoryEntry, FileSystem, FileType, NativeFileSystem, WalkExcludes, WalkOptions,
};
pub use host::{HostInfo, NativePlatform, Platform, UserDirs};
pub use process::{
    Cancellation, CancellationToken, ConsoleMode, InputProgress, OutputMode, OwnedProcess,
    ProcessError, ProcessJob, ProcessRunner, ProcessSpec, SystemProcessRunner,
};
pub use watch::{NativeWatchBackend, WatchBackend, WatchEvent, WatchEventKind, WatchHandle};

/// Encode a native UTF-8 path with slash separators, preserving its components.
pub fn slash_separated_path(path: &str) -> String {
    path.replace(std::path::MAIN_SEPARATOR, "/")
}
