use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zess_platform::{Cancellation, FileSystem, InputProgress, ProcessRunner};
use zess_protocol::{ConnectionError, Retriable, VersionInfo};

use crate::{
    ProgressReporter, RemoteProgress, RemoteStage, ServerArtifacts, ServerTarget, SshTarget,
    multiplexed_ssh::hash_ssh_target, ssh::classify_process_error,
};

#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, Copy)]
pub enum ProxyMode {
    Single,
    Multiplexed,
}

impl ProxyMode {
    const fn command(self) -> &'static str {
        match self {
            Self::Single => "remote-proxy",
            Self::Multiplexed => "remote-proxy --multiplex",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CachedProxyStatus {
    StaleBootstrap,
}

// Read the client's hello before reporting a stale installation, so the SSH
// input pipe remains open for the same initial exchange as a live proxy.
const STALE_POSIX: &str = r#"IFS= read -r hello && printf '%s\n' '"stale_bootstrap"'"#;
const STALE_WINDOWS: &str =
    r#"$null=[Console]::ReadLine();[Console]::WriteLine('"stale_bootstrap"')"#;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum InstallationSource {
    Cargo,
    Path,
    Release { version: String },
}

#[derive(Deserialize, Serialize)]
struct BootstrapCandidate {
    platform: ServerTarget,
    source: InstallationSource,
}

#[derive(Deserialize, Serialize)]
struct BootstrapRecord {
    #[serde(flatten)]
    candidate: BootstrapCandidate,
    hello: VersionInfo,
    mux_version: Option<u32>,
}

pub struct BootstrapCache(PathBuf);

impl BootstrapCache {
    pub(crate) fn new(
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<Option<Self>, ConnectionError> {
        let Some(directory) = &target.bootstrap_cache else {
            return Ok(None);
        };
        let mut hash = Sha256::new();
        hash.update(b"zess ssh bootstrap profile\0");
        if !hash_ssh_target(&mut hash, target, runner)? {
            return Ok(None);
        }
        let key: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Some(Self(directory.join(format!("{key}.json")))))
    }

    fn read(&self) -> Option<BootstrapRecord> {
        let file = fs::File::open(&self.0).ok()?;
        serde_json::from_reader(io::BufReader::new(file)).ok()
    }

    fn write(&self, record: &BootstrapRecord) -> io::Result<()> {
        let directory = self.0.parent().expect("bootstrap cache directory");
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, record)?;
        file.flush()?;
        file.persist(&self.0)?;
        Ok(())
    }

    pub(crate) fn remove(&self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct ProxyLaunch {
    pub(crate) command: String,
    candidate: Option<BootstrapCandidate>,
}

impl ProxyLaunch {
    const fn from_command(command: String) -> Self {
        Self {
            command,
            candidate: None,
        }
    }

    pub(crate) fn remember(
        self,
        cache: Option<&BootstrapCache>,
        hello: VersionInfo,
        mux_version: Option<u32>,
    ) {
        if let (Some(candidate), Some(cache)) = (self.candidate, cache) {
            let _ = cache.write(&BootstrapRecord {
                candidate,
                hello,
                mux_version,
            });
        }
    }
}

pub trait ServerBootstrap: Send + Sync {
    /// Returns a complete SSH command that starts the prepared proxy.
    fn prepare(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError>;

    fn prepare_mux(
        &self,
        _target: &SshTarget,
        _runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError> {
        Err(ConnectionError::non_retryable(anyhow!(
            "SSH bootstrap does not support multiplexing"
        )))
    }

    #[doc(hidden)]
    fn plan_launch(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
        mode: ProxyMode,
        _cache: Option<&BootstrapCache>,
    ) -> Result<ProxyLaunch, ConnectionError> {
        let command = match mode {
            ProxyMode::Single => self.prepare(target, runner)?,
            ProxyMode::Multiplexed => self.prepare_mux(target, runner)?,
        };
        Ok(ProxyLaunch::from_command(command))
    }
}

pub(crate) fn launch_proxy<T>(
    target: &SshTarget,
    bootstrap: &dyn ServerBootstrap,
    runner: &dyn ProcessRunner,
    mode: ProxyMode,
    cache: Option<&BootstrapCache>,
    mut launch: impl FnMut(&str) -> Result<Option<T>, ConnectionError>,
) -> Result<(ProxyLaunch, T), ConnectionError> {
    let plan = bootstrap.plan_launch(target, runner, mode, cache)?;
    if let Some(connection) = launch(&plan.command)? {
        return Ok((plan, connection));
    }
    if let Some(cache) = cache {
        cache.remove();
    }
    let plan = bootstrap.plan_launch(target, runner, mode, None)?;
    let connection = launch(&plan.command)?.ok_or_else(|| {
        ConnectionError::retryable(anyhow!("remote server installation became unavailable"))
    })?;
    Ok((plan, connection))
}

fn powershell(script: &str) -> String {
    let script = format!("[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);{script}");
    let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",
        BASE64_STANDARD.encode(bytes)
    )
}

fn execute(
    runner: &dyn ProcessRunner,
    target: &SshTarget,
    command: &str,
    input: Option<&[u8]>,
    cancellation: &dyn Cancellation,
) -> Result<Vec<u8>, ConnectionError> {
    let output = runner
        .output(&target.command(command)?, input, cancellation)
        .map_err(classify_process_error)?;
    if !output.status.success() {
        return Err(ConnectionError::retryable(anyhow!(
            "SSH command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

fn detect_platform(
    target: &SshTarget,
    runner: &dyn ProcessRunner,
) -> Result<ServerTarget, ConnectionError> {
    target.report(RemoteProgress::Stage(RemoteStage::DetectingPlatform));
    let posix = execute(
        runner,
        target,
        "sh -c 'uname -s; uname -m'",
        None,
        &super::ssh::Deadline::new(target),
    );
    match posix {
        Ok(bytes) => {
            let output = String::from_utf8_lossy(&bytes);
            let mut lines = output.lines();
            match (lines.next(), lines.next()) {
                (Some("Linux"), Some("x86_64")) => Ok(ServerTarget::LinuxX86_64),
                (Some(os), Some(arch)) => Err(ConnectionError::non_retryable(anyhow!(
                    "unsupported remote platform {os}/{arch}"
                ))),
                _ => Err(ConnectionError::non_retryable(anyhow!(
                    "invalid remote platform probe response"
                ))),
            }
        }
        Err(error) if !error.is_retriable() => Err(error),
        Err(_) => {
            target
                .check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            let output = execute(runner, target, &powershell("[Console]::WriteLine('Windows');if($env:PROCESSOR_ARCHITEW6432){[Console]::WriteLine($env:PROCESSOR_ARCHITEW6432)}else{[Console]::WriteLine($env:PROCESSOR_ARCHITECTURE)}"), None, &super::ssh::Deadline::new(target)).map_err(|error| error.context("detect remote platform"))?;
            let output = String::from_utf8_lossy(&output);
            let mut lines = output.trim_start_matches('\u{feff}').lines();
            match (lines.next(), lines.next()) {
                (Some("Windows"), Some("AMD64")) => Ok(ServerTarget::WindowsX86_64),
                (os, arch) => Err(ConnectionError::non_retryable(anyhow!(
                    "unsupported remote platform {}/{}",
                    os.unwrap_or("unknown"),
                    arch.unwrap_or("unknown")
                ))),
            }
        }
    }
}

pub struct SshBootstrap {
    pub artifacts: Arc<dyn ServerArtifacts>,
    pub filesystem: Arc<dyn FileSystem>,
}

impl ServerBootstrap for SshBootstrap {
    fn prepare(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError> {
        Ok(self
            .prepare_candidate(target, runner)?
            .launch(ProxyMode::Single)
            .command)
    }

    fn prepare_mux(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError> {
        Ok(self
            .prepare_candidate(target, runner)?
            .launch(ProxyMode::Multiplexed)
            .command)
    }

    fn plan_launch(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
        mode: ProxyMode,
        cache: Option<&BootstrapCache>,
    ) -> Result<ProxyLaunch, ConnectionError> {
        if let Some(record) = cache.and_then(BootstrapCache::read)
            && matches!(&record.candidate.source, InstallationSource::Release { version } if version == zess_build::version())
        {
            return Ok(record.candidate.cached_launch(mode));
        }
        Ok(self.prepare_candidate(target, runner)?.launch(mode))
    }
}

impl SshBootstrap {
    fn prepare_candidate(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<BootstrapCandidate, ConnectionError> {
        let platform = detect_platform(target, runner)?;
        let remote = RemotePlatform::new(platform);
        self.prepare_release(target, runner, platform, &remote)?;
        Ok(BootstrapCandidate {
            platform,
            source: InstallationSource::Release {
                version: zess_build::version().to_owned(),
            },
        })
    }

    fn prepare_release(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
        platform: ServerTarget,
        remote: &RemotePlatform,
    ) -> Result<(), ConnectionError> {
        target.report(RemoteProgress::Stage(RemoteStage::CheckingCache));
        match execute(
            runner,
            target,
            &remote.check(),
            None,
            &super::ssh::Deadline::new(target),
        ) {
            Ok(_) => return Ok(()),
            Err(error) if !error.is_retriable() => return Err(error),
            Err(_) => {}
        }
        target
            .check_cancellation()
            .map_err(ConnectionError::non_retryable)?;
        let artifact = self
            .artifacts
            .get(platform, target, target.progress.as_deref())
            .map_err(ConnectionError::retryable)?;
        if artifact.target != platform {
            return Err(ConnectionError::non_retryable(anyhow!(
                "server artifact targets the wrong platform"
            )));
        }
        let bytes = self
            .filesystem
            .read(&artifact.path)
            .context("read server artifact")
            .map_err(ConnectionError::retryable)?;
        let hash: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if hash != artifact.sha256.to_ascii_lowercase() {
            return Err(ConnectionError::non_retryable(anyhow!(
                "local server SHA-256 mismatch"
            )));
        }
        target.report(RemoteProgress::Stage(RemoteStage::Uploading));
        let upload = UploadProgress {
            reporter: target.progress.as_deref(),
            target,
            state: Mutex::new(UploadState {
                last_progress: Instant::now(),
                completed: 0,
                finished: false,
            }),
        };
        execute_upload(
            runner,
            target,
            &remote.install(&hash, bytes.len()),
            &bytes,
            &upload,
            &upload,
        )
        .map_err(|error| error.context("install remote server"))?;
        if !upload.state.lock().unwrap().finished {
            target.report(RemoteProgress::Stage(RemoteStage::Installing));
        }
        execute(
            runner,
            target,
            &remote.check(),
            None,
            &super::ssh::Deadline::new(target),
        )
        .map_err(|error| error.context("verify remote server cache"))?;
        Ok(())
    }
}

struct UploadProgress<'a> {
    reporter: Option<&'a dyn ProgressReporter>,
    target: &'a SshTarget,
    state: Mutex<UploadState>,
}

struct UploadState {
    last_progress: Instant,
    completed: u64,
    finished: bool,
}

impl Cancellation for UploadProgress<'_> {
    fn check(&self) -> Result<()> {
        self.target.check_cancellation()?;
        let (within_deadline, finished) = {
            let state = self.state.lock().unwrap();
            (
                state.last_progress.elapsed() < Duration::from_secs(120),
                state.finished,
            )
        };
        ensure!(
            within_deadline,
            if finished {
                "remote server installation timed out"
            } else {
                "SSH server upload stalled"
            }
        );
        Ok(())
    }
}

impl InputProgress for UploadProgress<'_> {
    fn written(&self, completed: u64, total: u64) {
        let mut state = self.state.lock().unwrap();
        if completed > state.completed {
            state.completed = completed;
            state.last_progress = Instant::now();
        }
        let finished = completed == total && !state.finished;
        if finished {
            state.finished = true;
            state.last_progress = Instant::now();
        }
        drop(state);
        if let Some(reporter) = self.reporter {
            reporter.report(RemoteProgress::Transfer {
                stage: RemoteStage::Uploading,
                completed,
                total: Some(total),
            });
            if finished {
                reporter.report(RemoteProgress::Stage(RemoteStage::Installing));
            }
        }
    }
}

fn execute_upload(
    runner: &dyn ProcessRunner,
    target: &SshTarget,
    command: &str,
    input: &[u8],
    cancellation: &dyn Cancellation,
    progress: &UploadProgress<'_>,
) -> Result<(), ConnectionError> {
    let output = runner
        .output_with_progress(
            &target.command(command)?,
            Some(input),
            cancellation,
            progress,
        )
        .map_err(classify_process_error)?;
    if !output.status.success() {
        return Err(ConnectionError::retryable(anyhow!(
            "SSH command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn windows_proxy(executable: &str, mode: ProxyMode) -> String {
    let command = mode.command();
    format!(
        "$s=[Diagnostics.ProcessStartInfo]::new();$s.FileName={executable};$s.Arguments='{command}';$s.UseShellExecute=$false;$p=[Diagnostics.Process]::Start($s);$p.WaitForExit();exit $p.ExitCode"
    )
}

struct RemotePlatform(ServerTarget);

impl RemotePlatform {
    const fn new(target: ServerTarget) -> Self {
        Self(target)
    }

    fn command(&self, posix: &str, windows: &str) -> String {
        match self.0 {
            ServerTarget::LinuxX86_64 => format!("sh -c {}", quote(posix)),
            ServerTarget::WindowsX86_64 => powershell(windows),
        }
    }

    fn check_scripts() -> (String, String) {
        let posix = format!(
            "d=\"$HOME/.cache/zess/servers/{}/current\"; test -x \"$d/zess\" && test -f \"$d/source.sha256\" && test -f \"$d/installed.sha256\" && cd \"$d\" && sha256sum -c --status installed.sha256",
            zess_build::version()
        );
        let windows = format!(
            "$ErrorActionPreference='Stop';{} $p=Join-Path $d 'zess.exe';$h=Join-Path $d 'sha256';$verified=(Test-Path -LiteralPath $p) -and (Test-Path -LiteralPath $h) -and ((Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLowerInvariant() -eq ([IO.File]::ReadAllText($h)).Trim());",
            windows_dir()
        );
        (posix, windows)
    }

    fn check(&self) -> String {
        let (posix, windows) = Self::check_scripts();
        self.command(&posix, &format!("{windows}if(!$verified){{exit 1}}"))
    }

    fn install(&self, hash: &str, length: usize) -> String {
        let posix = format!(
            "set -eu; umask 077; base=\"$HOME/.cache/zess/servers/{}\"; d=\"$base/current\"; mkdir -p \"$base\"; t=$(mktemp -d \"$base/install.XXXXXXXX\"); link=\"$base/.current.$$\"; trap 'rm -f \"$link\"; if [ -n \"$t\" ]; then rm -rf \"$t\"; fi' EXIT; trap 'exit 1' HUP INT TERM; head -c {length} > \"$t/archive.tar.gz\"; test \"$(wc -c < \"$t/archive.tar.gz\")\" -eq {length} || {{ echo 'server upload truncated' >&2; exit 1; }}; h=$(sha256sum \"$t/archive.tar.gz\"); h=${{h%% *}}; [ \"$h\" = '{hash}' ] || {{ echo 'server SHA-256 mismatch' >&2; exit 1; }}; tar -xzf \"$t/archive.tar.gz\" -C \"$t\"; rm \"$t/archive.tar.gz\"; test -x \"$t/patchelf\"; test -f \"$t/lib/ld-linux-x86-64.so.2\"; \"$t/patchelf\" --set-interpreter \"$d/lib/ld-linux-x86-64.so.2\" --set-rpath '$ORIGIN/lib' \"$t/zess\"; chmod 700 \"$t/zess\"; printf '%s' '{hash}' > \"$t/source.sha256\"; (cd \"$t\"; sha256sum zess lib/* > installed.sha256); ln -s \"$t\" \"$link\"; mv -Tf \"$link\" \"$d\"; t=''",
            zess_build::version()
        );
        let windows = format!(
            "$ErrorActionPreference='Stop';{} [IO.Directory]::CreateDirectory($d)>$null;$t=Join-Path $d ([Guid]::NewGuid().ToString()+'.tmp');try{{$f=[IO.File]::Create($t);try{{$source=[Console]::OpenStandardInput();$remaining=[long]{length};$buffer=New-Object byte[] 65536;while($remaining -gt 0){{$n=$source.Read($buffer,0,[int][Math]::Min($buffer.Length,$remaining));if($n -eq 0){{throw 'server upload truncated'}};$f.Write($buffer,0,$n);$remaining-=$n}}}}finally{{$f.Dispose()}};if((Get-FileHash -Algorithm SHA256 -LiteralPath $t).Hash.ToLowerInvariant() -ne '{hash}'){{throw 'server SHA-256 mismatch'}};$dest=Join-Path $d 'zess.exe';if(Test-Path -LiteralPath $dest){{[IO.File]::Replace($t,$dest,[NullString]::Value)}}else{{[IO.File]::Move($t,$dest)}};[IO.File]::WriteAllText((Join-Path $d 'sha256'),'{hash}')}}catch{{[Console]::Error.WriteLine($_);exit 1}}finally{{if(Test-Path -LiteralPath $t){{Remove-Item -LiteralPath $t -Force}}}}",
            windows_dir()
        );
        self.command(&posix, &windows)
    }

    fn proxy_scripts(mode: ProxyMode) -> (String, String) {
        let posix = format!(
            "exec \"$HOME/.cache/zess/servers/{}/current/zess\" {}",
            zess_build::version(),
            mode.command()
        );
        let windows = format!(
            "{} {}",
            windows_dir(),
            windows_proxy("Join-Path $d 'zess.exe'", mode)
        );
        (posix, windows)
    }

    fn proxy(&self, mode: ProxyMode) -> String {
        let (posix, windows) = Self::proxy_scripts(mode);
        self.command(&posix, &windows)
    }

    fn cached_proxy(&self, mode: ProxyMode) -> String {
        let (posix_check, windows_check) = Self::check_scripts();
        let (posix_proxy, windows_proxy) = Self::proxy_scripts(mode);
        self.command(
            &format!("if ({posix_check}); then {posix_proxy}; else {STALE_POSIX}; fi"),
            &format!(
                "try{{{windows_check}}}catch{{$verified=$false}};if($verified){{{windows_proxy}}}else{{{STALE_WINDOWS}}}"
            ),
        )
    }
}

const FIND_INSTALLED_POSIX: &str = r#"p="$HOME/.cargo/bin/zess"; if [ -f "$p" ] && [ -x "$p" ]; then location=cargo; elif command -v zess >/dev/null 2>&1; then location=path; else location=missing; fi;"#;
const FIND_INSTALLED_WINDOWS: &str = "$p=Join-Path $HOME '.cargo/bin/zess.exe';if(Test-Path -LiteralPath $p -PathType Leaf){$location='cargo'}elseif(Get-Command zess.exe -CommandType Application -ErrorAction SilentlyContinue){$location='path'}else{$location='missing'};";

impl BootstrapCandidate {
    fn launch(self, mode: ProxyMode) -> ProxyLaunch {
        let remote = RemotePlatform::new(self.platform);
        let command = match self.source {
            InstallationSource::Cargo => remote.command(
                &format!(r#"exec "$HOME/.cargo/bin/zess" {}"#, mode.command()),
                &windows_proxy("Join-Path $HOME '.cargo/bin/zess.exe'", mode),
            ),
            InstallationSource::Path => remote.command(
                &format!("exec zess {}", mode.command()),
                &windows_proxy(
                    "(Get-Command zess.exe -CommandType Application -ErrorAction Stop).Path",
                    mode,
                ),
            ),
            InstallationSource::Release { .. } => remote.proxy(mode),
        };
        ProxyLaunch {
            command,
            candidate: Some(self),
        }
    }

    fn cached_launch(self, mode: ProxyMode) -> ProxyLaunch {
        let remote = RemotePlatform::new(self.platform);
        let proxy = mode.command();
        let command = match self.source {
            InstallationSource::Cargo => remote.command(
                &format!(r#"p="$HOME/.cargo/bin/zess"; if [ -f "$p" ] && [ -x "$p" ]; then exec "$p" {proxy}; else {STALE_POSIX}; fi"#),
                &format!(
                    "$p=Join-Path $HOME '.cargo/bin/zess.exe';if(Test-Path -LiteralPath $p -PathType Leaf){{{}}}else{{{STALE_WINDOWS}}}",
                    windows_proxy("$p", mode),
                ),
            ),
            InstallationSource::Path => remote.command(
                &format!("if command -v zess >/dev/null 2>&1; then exec zess {proxy}; else {STALE_POSIX}; fi"),
                &format!(
                    "$p=Get-Command zess.exe -CommandType Application -ErrorAction SilentlyContinue;if($p){{{}}}else{{{STALE_WINDOWS}}}",
                    windows_proxy("$p.Path", mode),
                ),
            ),
            InstallationSource::Release { .. } => remote.cached_proxy(mode),
        };
        ProxyLaunch {
            command,
            candidate: Some(self),
        }
    }
}

pub struct InstalledSshBootstrap;

impl ServerBootstrap for InstalledSshBootstrap {
    fn prepare(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError> {
        Ok(self
            .prepare_candidate(target, runner)?
            .launch(ProxyMode::Single)
            .command)
    }

    fn prepare_mux(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<String, ConnectionError> {
        Ok(self
            .prepare_candidate(target, runner)?
            .launch(ProxyMode::Multiplexed)
            .command)
    }

    fn plan_launch(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
        mode: ProxyMode,
        cache: Option<&BootstrapCache>,
    ) -> Result<ProxyLaunch, ConnectionError> {
        if let Some(record) = cache.and_then(BootstrapCache::read)
            && matches!(
                record.candidate.source,
                InstallationSource::Cargo | InstallationSource::Path
            )
        {
            return Ok(record.candidate.cached_launch(mode));
        }
        Ok(self.prepare_candidate(target, runner)?.launch(mode))
    }
}

impl InstalledSshBootstrap {
    fn prepare_candidate(
        &self,
        target: &SshTarget,
        runner: &dyn ProcessRunner,
    ) -> Result<BootstrapCandidate, ConnectionError> {
        let platform = detect_platform(target, runner)?;
        let remote = RemotePlatform::new(platform);
        target.report(RemoteProgress::Stage(RemoteStage::CheckingInstalledServer));
        let probe = remote.command(
            &format!(r#"{FIND_INSTALLED_POSIX} printf '%s\n' "$location""#),
            &format!("{FIND_INSTALLED_WINDOWS}[Console]::WriteLine($location)"),
        );
        let output = execute(
            runner,
            target,
            &probe,
            None,
            &super::ssh::Deadline::new(target),
        )
        .map_err(|error| error.context("find installed Zess on the remote host"))?;
        let output = String::from_utf8_lossy(&output);
        let source = match output.trim_start_matches('\u{feff}').trim() {
            "cargo" => InstallationSource::Cargo,
            "path" => InstallationSource::Path,
            "missing" => {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "Zess was not found on the remote host. Install a compatible Zess build with `cargo install --path . --force` as the SSH user, or put a compatible executable on the SSH user's PATH."
                )));
            }
            _ => {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "invalid remote Zess probe response"
                )));
            }
        };
        Ok(BootstrapCandidate { platform, source })
    }
}

fn windows_dir() -> String {
    format!(
        "$d=Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Zess/servers/{}';",
        zess_build::version()
    )
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
