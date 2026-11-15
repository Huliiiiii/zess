use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use fnv::FnvHasher;
use xxhash_rust::xxh3::xxh3_64;

use crate::{ServerId, Stream};

const SHORT_TEMP_DIR: &str = "/tmp";

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid takes no arguments and has no memory safety preconditions.
    unsafe { libc::geteuid() }
}

fn socket_path_fits(directory: &Path, relative_path: &Path) -> bool {
    SocketAddr::from_pathname(directory.join(relative_path)).is_ok()
}

fn session_directory() -> PathBuf {
    let uid = effective_uid();
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map_or_else(
            || std::env::temp_dir().join(format!("zess-{uid}")),
            |runtime| runtime.join("zess"),
        );

    let directory = root.join("run");
    let socket_name = format!("{}.sock", ServerId(0));
    if socket_path_fits(&directory, Path::new(&socket_name)) {
        return directory;
    }

    // Keep distinct runtime directories isolated even when their sockets need shorter paths.
    let hash = xxh3_64(root.as_os_str().as_bytes());
    Path::new(SHORT_TEMP_DIR)
        .join(format!("zess-{uid}-{hash:016x}"))
        .join("run")
}

fn check_directory_owner(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if !metadata.file_type().is_dir() || metadata.uid() != effective_uid() {
        bail!(
            "runtime directory must be a directory owned by the current user: {}",
            path.display()
        );
    }
    Ok(())
}

const DIRECTORY_MODE: u32 = 0o700;

fn ensure_private_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    let metadata = fs::symlink_metadata(path)?;
    check_directory_owner(path, &metadata)?;
    if metadata.mode() & 0o777 != DIRECTORY_MODE {
        fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))?;
    }
    Ok(())
}

fn runtime_root(directory: &Path) -> &Path {
    directory.parent().expect("runtime directory has a parent")
}

fn prepare_runtime_directory(directory: &Path) -> Result<()> {
    ensure_private_directory(runtime_root(directory))?;
    ensure_private_directory(directory)
}

#[derive(PartialEq, Eq)]
pub(crate) struct SocketIdentity {
    device: u64,
    inode: u64,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SocketPath(PathBuf);

impl From<PathBuf> for SocketPath {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

impl SocketPath {
    pub fn server_id(&self) -> Option<ServerId> {
        self.0.file_stem()?.to_str()?.parse().ok()
    }

    pub fn is_present(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.0) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn identity(&self) -> io::Result<SocketIdentity> {
        let metadata = fs::symlink_metadata(&self.0)?;
        Ok(SocketIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub(crate) fn remove_if_same(&self, identity: &SocketIdentity) -> io::Result<()> {
        match self.identity() {
            Ok(current) if current == *identity => fs::remove_file(&self.0),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn remove_stale(&self) -> Result<()> {
        let metadata = match fs::symlink_metadata(&self.0) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !metadata.file_type().is_socket() {
            bail!("socket path is occupied: {}", self.display());
        }
        match Stream::connect(self) {
            Ok(_) => bail!("a server is already listening at {}", self.display()),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                fs::remove_file(&self.0).context("remove stale server socket")
            }
            Err(error) => Err(error).context("check existing server socket"),
        }
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn display(&self) -> std::path::Display<'_> {
        self.0.display()
    }

    pub fn log_path(&self) -> PathBuf {
        self.0.with_extension("log")
    }

    pub fn prepare_parent(&self) -> Result<()> {
        if let Some(parent) = self.0.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }

    fn in_directory(id: ServerId, directory: &Path) -> Self {
        Self(directory.join(format!("{id}.sock")))
    }

    pub fn by_id(id: ServerId) -> Result<Self> {
        let directory = session_directory();
        prepare_runtime_directory(&directory)?;
        Ok(Self::in_directory(id, &directory))
    }

    pub fn for_workspace(workspace: &Path) -> Result<Self> {
        let workspace = workspace
            .canonicalize()
            .context("open workspace directory")?;
        let directory = session_directory();
        prepare_runtime_directory(&directory)?;
        let bytes = workspace.as_os_str().as_bytes();
        let socket = Self::in_directory(ServerId(xxh3_64(bytes)), &directory);
        if matches!(fs::symlink_metadata(socket.as_path()), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            let mut fnv = FnvHasher::default();
            fnv.write(bytes);
            let mut legacy = DefaultHasher::new();
            workspace.hash(&mut legacy);
            for id in [ServerId(fnv.finish()), ServerId(legacy.finish())] {
                let legacy = Self::in_directory(id, &directory);
                if fs::symlink_metadata(legacy.as_path())
                    .is_ok_and(|metadata| metadata.file_type().is_socket())
                    && Stream::connect(&legacy).is_ok()
                {
                    return Ok(legacy);
                }
            }
        }
        Ok(socket)
    }

    pub fn discover() -> Result<Vec<Self>> {
        let directory = session_directory();
        for path in [runtime_root(&directory), directory.as_path()] {
            let metadata = match fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error).context("check server runtime directory"),
            };
            check_directory_owner(path, &metadata)?;
            if metadata.mode() & 0o022 != 0 {
                bail!(
                    "server runtime directory is writable by other users: {}",
                    path.display()
                );
            }
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("read server runtime directory"),
        };
        let mut sockets = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_socket()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "sock")
            {
                sockets.push(Self(entry.path()));
            }
        }
        sockets.sort();
        Ok(sockets)
    }
}
