#[cfg(windows)]
mod console;
mod filesystem;
mod host;
mod process;
mod watch;

use std::borrow::Cow;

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

/// Display an absolute path from the local or remote filesystem.
pub fn display_absolute_path(path: &str) -> Cow<'_, str> {
    let Some(verbatim) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if matches!(
        verbatim.as_bytes(),
        [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
    ) {
        return Cow::Borrowed(verbatim);
    }
    if let Some(unc) = verbatim.strip_prefix(r"UNC\") {
        return Cow::Owned(format!(r"\\{unc}"));
    }
    Cow::Borrowed(path)
}
