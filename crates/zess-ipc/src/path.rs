use std::{fmt, str::FromStr};

use anyhow::{Result, bail};

#[derive(Clone, Copy)]
pub struct ServerId(pub(crate) u64);

impl ServerId {
    pub fn for_name(name: &str) -> Self {
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        hash.update(b"zess session name\0");
        hash.update(name.as_bytes());
        Self(hash.digest())
    }
}

impl fmt::Display for ServerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:016x}", self.0)
    }
}

impl FromStr for ServerId {
    type Err = anyhow::Error;

    fn from_str(id: &str) -> Result<Self> {
        if id.len() != 16 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("server ID must be the 16-digit hexadecimal ID from `zess session list`");
        }
        Ok(Self(u64::from_str_radix(id, 16)?))
    }
}

#[cfg(unix)]
#[path = "unix/path.rs"]
mod backend;
#[cfg(windows)]
#[path = "windows/path.rs"]
mod backend;

#[cfg(unix)]
pub(crate) use backend::SocketIdentity;
pub use backend::SocketPath;

impl SocketPath {
    pub fn for_askpass() -> Result<(Self, tempfile::TempDir)> {
        const PREFIX: &str = "zess-askpass-";
        const RANDOM_BYTES: usize = 6;
        const SOCKET_NAME: &str = "askpass.sock";

        let mut builder = tempfile::Builder::new();
        builder.prefix(PREFIX).rand_bytes(RANDOM_BYTES);
        #[cfg(unix)]
        let directory = {
            use std::{fs::Permissions, os::unix::fs::PermissionsExt};

            builder.permissions(Permissions::from_mode(backend::DIRECTORY_MODE));
            let relative =
                std::path::PathBuf::from(format!("{PREFIX}{}", "0".repeat(RANDOM_BYTES)))
                    .join(SOCKET_NAME);
            let base = std::path::absolute(tempfile::env::temp_dir())?;
            if backend::socket_path_fits(&base, &relative) {
                builder.tempdir_in(base)?
            } else {
                builder.tempdir_in(backend::SHORT_TEMP_DIR)?
            }
        };
        #[cfg(windows)]
        let directory = builder.tempdir()?;
        let endpoint = Self::private(directory.path().join(SOCKET_NAME));
        Ok((endpoint, directory))
    }
}
