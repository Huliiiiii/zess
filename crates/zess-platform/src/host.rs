use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::SystemTime,
};

use anyhow::Result;
use etcetera::BaseStrategy;

pub struct HostInfo {
    pub os: &'static str,
    pub arch: &'static str,
}

pub struct UserDirs {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub runtime: Option<PathBuf>,
}

impl UserDirs {
    pub fn zess_config_dir(&self) -> PathBuf {
        self.config.join("zess")
    }

    pub fn zess_init_files(&self) -> [PathBuf; 2] {
        let directory = self.zess_config_dir();
        ["init.w", "init.wisp"].map(|name| directory.join(name))
    }
}

pub trait Platform: Send + Sync {
    fn host_info(&self) -> HostInfo;
    fn user_dirs(&self) -> Result<UserDirs>;
    fn current_dir(&self) -> std::io::Result<PathBuf>;
    fn current_exe(&self) -> std::io::Result<PathBuf>;
    /// The installation path, which can point to a newer build after an upgrade.
    fn installed_executable(&self) -> Result<PathBuf> {
        Ok(self.current_exe()?)
    }
    /// The running build, even if the installation has since been replaced.
    fn helper_executable(&self) -> std::io::Result<PathBuf> {
        self.current_exe()
    }
    fn absolute_path(&self, path: &Path) -> std::io::Result<PathBuf>;
    fn process_id(&self) -> u32;
    fn system_time(&self) -> SystemTime;
    /// Returns an environment value exposed by this host provider.
    fn environment(&self, _name: &OsStr) -> Option<OsString> {
        None
    }
}

pub struct NativePlatform;

impl NativePlatform {
    pub fn check_executable(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(
            path.is_absolute() && path.metadata()?.is_file(),
            "expected an absolute path to an executable file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: The NUL-terminated path remains live throughout access.
            if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(())
    }

    /// Runs the replacement in this terminal and propagates its exit status.
    pub fn replace_process(&self, program: &Path, args: &[&str]) -> std::io::Result<()> {
        let mut command = std::process::Command::new(program);
        command.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;

            Err(command.exec())
        }
        #[cfg(windows)]
        {
            let status = command.status()?;
            std::process::exit(status.code().unwrap_or(1))
        }
    }

    /// Path a child process can execute to run a helper while this process lives.
    pub fn helper_executable(&self) -> std::io::Result<PathBuf> {
        if cfg!(target_os = "linux") {
            // Keep the procfs link intact across upgrades. The child resolves it,
            // so "self" would refer to the child instead of this process.
            Ok(format!("/proc/{}/exe", self.process_id()).into())
        } else {
            self.current_exe()
        }
    }
}

impl Platform for NativePlatform {
    fn host_info(&self) -> HostInfo {
        HostInfo {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    fn user_dirs(&self) -> Result<UserDirs> {
        let strategy = etcetera::choose_base_strategy()?;
        Ok(UserDirs {
            home: strategy.home_dir().to_owned(),
            config: strategy.config_dir(),
            data: strategy.data_dir(),
            cache: strategy.cache_dir(),
            runtime: strategy.runtime_dir(),
        })
    }

    fn current_dir(&self) -> std::io::Result<PathBuf> {
        std::env::current_dir()
    }

    fn current_exe(&self) -> std::io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn installed_executable(&self) -> Result<PathBuf> {
        // Linux appends " (deleted)" to current_exe after an atomic reinstall.
        static PROGRAM: LazyLock<std::io::Result<PathBuf>> = LazyLock::new(std::env::current_exe);
        PROGRAM
            .as_ref()
            .cloned()
            .map_err(|error| anyhow::anyhow!("locate Zess executable: {error}"))
    }

    fn helper_executable(&self) -> std::io::Result<PathBuf> {
        NativePlatform::helper_executable(self)
    }

    fn absolute_path(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::path::absolute(path)
    }

    fn process_id(&self) -> u32 {
        std::process::id()
    }

    fn system_time(&self) -> SystemTime {
        SystemTime::now()
    }

    fn environment(&self, name: &OsStr) -> Option<OsString> {
        std::env::var_os(name)
    }
}
