use std::{
    ffi::OsStr,
    fs,
    io::{BufReader, Read, Write},
    path::Path,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zess_ipc::framing;
use zess_platform::{Cancellation, OwnedProcess, ProcessRunner};
use zess_protocol::{ClientMessage, ConnectionError, ServerMessage, VersionInfo};

use crate::{
    Mux, MuxRole, RemoteProgress, RemoteStage, ServerBootstrap, SshTarget,
    bootstrap::{BootstrapCache, CachedProxyStatus, ProxyMode, launch_proxy},
    ssh::{Deadline, classify_process_error},
};

const MUX_VERSION: u32 = 1;
const HELLO_LIMIT: usize = 64 * 1024;

fn hash_field(hash: &mut Sha256, field: Option<&OsStr>) {
    match field {
        Some(field) => {
            let bytes = field.as_encoded_bytes();
            hash.update([1]);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        None => hash.update([0]),
    }
}

pub(crate) fn hash_ssh_target(
    hash: &mut Sha256,
    target: &SshTarget,
    runner: &dyn ProcessRunner,
) -> Result<bool, ConnectionError> {
    hash_field(hash, Some(OsStr::new(&target.host)));
    hash_field(hash, target.user.as_deref().map(OsStr::new));
    hash.update(
        target
            .port
            .map_or(0, |port| u32::from(port) + 1)
            .to_le_bytes(),
    );
    hash_field(hash, target.jump_host.as_deref().map(OsStr::new));

    for variable in [
        "HOME",
        "USERPROFILE",
        "USER",
        "LOGNAME",
        "USERNAME",
        "PATH",
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "SSH_ASKPASS",
        "SSH_ASKPASS_REQUIRE",
        "SSH_SK_PROVIDER",
        "KRB5CCNAME",
        "KRB5_CONFIG",
    ] {
        hash_field(hash, runner.environment(OsStr::new(variable)).as_deref());
    }

    hash_field(hash, target.identity_file.as_deref().map(Path::as_os_str));
    hash_field(hash, target.config_file.as_deref().map(Path::as_os_str));
    if let Some(identity) = &target.identity_file {
        let revision = fs::metadata(identity)
            .ok()
            .and_then(|metadata| Some((metadata.len(), metadata.modified().ok()?)));
        hash_field(
            hash,
            revision
                .map(|revision| format!("{revision:?}"))
                .as_deref()
                .map(OsStr::new),
        );
    }
    // OpenSSH evaluates Host, Match and Include, including its system defaults.
    target.hash_effective_configuration(hash, runner)
}

pub fn ssh_transport_profile(
    target: &SshTarget,
    program: &Path,
    runner: &dyn ProcessRunner,
) -> Result<String, ConnectionError> {
    let mut hash = Sha256::new();
    hash.update(b"zess ssh transport profile\0");
    hash.update(MUX_VERSION.to_le_bytes());
    hash.update(zess_protocol::PROTOCOL_VERSION.to_le_bytes());
    hash_field(&mut hash, Some(program.as_os_str()));
    hash_field(&mut hash, Some(OsStr::new(zess_build::version())));
    if !hash_ssh_target(&mut hash, target, runner)? {
        // An opaque route can connect, but each attempt needs its own local transport.
        let nonce = tempfile::Builder::new()
            .rand_bytes(24)
            .tempfile()
            .context("allocate an isolated SSH transport profile")
            .map_err(ConnectionError::retryable)?;
        hash.update(b"isolated SSH transport\0");
        hash_field(&mut hash, Some(nonce.path().as_os_str()));
    }

    // Pair the shorter IPC name with a full profile check in the local handshake.
    Ok(crate::sha256_hex(hash.finalize()))
}

#[derive(Deserialize, Serialize)]
struct MuxHello {
    mux_version: u32,
    version: VersionInfo,
}

impl MuxHello {
    fn new() -> Self {
        Self {
            mux_version: MUX_VERSION,
            version: VersionInfo::new(zess_build::version()),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "One reply passes from the SSH greeting worker to the handshake, which matches the legacy message directly."
)]
#[derive(Deserialize)]
#[serde(untagged)]
enum BootstrapReply {
    Hello(MuxHello),
    Status(CachedProxyStatus),
    Legacy(ServerMessage),
}

pub fn open_server_mux(
    reader: impl Read + Send + 'static,
    mut writer: impl Write + Send + 'static,
) -> Result<Mux> {
    let mut reader = BufReader::new(reader);
    let frame = framing::read(&mut reader, HELLO_LIMIT)?.context("missing SSH multiplex hello")?;
    let ClientMessage::Hello { version: peer } = framing::decode(&frame)? else {
        anyhow::bail!("remote SSH multiplexer expected hello");
    };
    let hello = MuxHello::new();
    framing::write(&mut writer, &hello)?;
    writer.flush()?;
    hello.version.check_compatible(&peer)?;
    Ok(Mux::new(reader, writer, MuxRole::Server)?)
}

struct SshProcess {
    process: OwnedProcess,
    diagnostics: Option<JoinHandle<()>>,
}

impl Drop for SshProcess {
    fn drop(&mut self) {
        let _ = self.process.kill();
        if let Some(diagnostics) = self.diagnostics.take() {
            let _ = diagnostics.join();
        }
    }
}

pub struct SshMux {
    mux: Mux,
    _ssh: SshProcess,
}

impl SshMux {
    pub fn connect(
        target: &SshTarget,
        bootstrap: &dyn ServerBootstrap,
        runner: &dyn ProcessRunner,
    ) -> Result<Self, ConnectionError> {
        let cache = BootstrapCache::new(target, runner)?;
        match launch_proxy(
            target,
            bootstrap,
            runner,
            ProxyMode::Multiplexed,
            cache.as_ref(),
            |command| Self::launch(target, command, runner),
        ) {
            Ok((plan, (connection, hello))) => {
                plan.remember(cache.as_ref(), hello.version, Some(hello.mux_version));
                Ok(connection)
            }
            Err(error) => {
                if let Some(cache) = cache {
                    cache.remove();
                }
                Err(error)
            }
        }
    }

    pub const fn mux(&self) -> &Mux {
        &self.mux
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The SSH launch owns the child and its pipes until the bootstrap worker returns them after the handshake or the deadline path kills the child and joins the worker."
    )]
    fn launch(
        target: &SshTarget,
        command: &str,
        runner: &dyn ProcessRunner,
    ) -> Result<Option<(Self, MuxHello)>, ConnectionError> {
        let result = (|| -> Result<_, ConnectionError> {
            target
                .check_cancellation()
                .map_err(ConnectionError::non_retryable)?;
            target.report(RemoteProgress::Stage(RemoteStage::Connecting));
            let mut process = runner
                .spawn(&target.command(command)?)
                .map_err(classify_process_error)?;
            let mut writer = process
                .take_stdin()
                .context("SSH stdin unavailable")
                .map_err(ConnectionError::retryable)?;
            let reader = process
                .take_stdout()
                .context("SSH stdout unavailable")
                .map_err(ConnectionError::retryable)?;
            let mut stderr = process
                .take_stderr()
                .context("SSH stderr unavailable")
                .map_err(ConnectionError::retryable)?;
            let reporter = target.progress.clone();
            let diagnostics = thread::Builder::new()
                .name("zess-ssh-diagnostics".into())
                .spawn(move || {
                    let mut bytes = [0; 1024];
                    while let Ok(count) = stderr.read(&mut bytes) {
                        if count == 0 {
                            break;
                        }
                        if let Some(reporter) = &reporter {
                            reporter.report(RemoteProgress::Diagnostic(
                                String::from_utf8_lossy(&bytes[..count]).into_owned(),
                            ));
                        }
                    }
                })
                .map_err(ConnectionError::retryable)?;
            let mut ssh = SshProcess {
                process,
                diagnostics: Some(diagnostics),
            };

            let (send, receive) = mpsc::sync_channel(1);
            let hello_worker = thread::Builder::new()
                .name("zess-ssh-mux-hello".into())
                .spawn(move || {
                    let result = (|| -> Result<_> {
                        let mut reader = BufReader::new(reader);
                        framing::write(
                            &mut writer,
                            &ClientMessage::Hello {
                                version: VersionInfo::new(zess_build::version()),
                            },
                        )?;
                        writer.flush()?;
                        let frame = framing::read(&mut reader, HELLO_LIMIT)?
                            .context("SSH closed before the remote multiplexing proxy was ready")?;
                        let reply: BootstrapReply = framing::decode(&frame)
                            .context("invalid SSH multiplexing proxy greeting")?;
                        Ok((reader, writer, reply))
                    })();
                    let _ = send.send(result);
                })
                .map_err(ConnectionError::retryable)?;
            let deadline = Deadline::new(target);
            let result = loop {
                if let Err(error) = deadline.check() {
                    let _ = ssh.process.kill();
                    break Err(error);
                }
                match receive.recv_timeout(Duration::from_millis(20)) {
                    Ok(result) => break result,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break Err(anyhow!("remote SSH multiplexing startup interrupted"));
                    }
                }
            };
            let _ = hello_worker.join();
            let (reader, writer, reply) = result.map_err(ConnectionError::retryable)?;
            let hello = match reply {
                BootstrapReply::Hello(hello) => hello,
                BootstrapReply::Status(CachedProxyStatus::StaleBootstrap) => return Ok(None),
                BootstrapReply::Legacy(ServerMessage::Hello { version }) => {
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "remote Zess build {} does not support SSH multiplexing",
                        version.build_id
                    )));
                }
                BootstrapReply::Legacy(_) => {
                    return Err(ConnectionError::non_retryable(anyhow!(
                        "remote SSH multiplexer did not send hello"
                    )));
                }
            };
            if hello.mux_version != MUX_VERSION {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "remote SSH multiplexer uses protocol {}, expected {MUX_VERSION}",
                    hello.mux_version,
                )));
            }
            VersionInfo::new(zess_build::version())
                .check_compatible(&hello.version)
                .map_err(ConnectionError::new)?;
            ssh.process
                .release_console()
                .map_err(ConnectionError::retryable)?;
            let mux =
                Mux::new(reader, writer, MuxRole::Client).map_err(ConnectionError::retryable)?;
            Ok(Some((Self { mux, _ssh: ssh }, hello)))
        })();
        result.map_err(|error| error.context(
            "Start the Zess SSH transport. Use a compatible Zess build with SSH multiplexing on the remote host"
        ))
    }
}
