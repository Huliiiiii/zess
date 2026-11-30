use std::{
    io::Write,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use zess_platform::{OwnedProcess, ProcessError, ProcessSpec, SystemProcessRunner};
use zess_protocol::{PROTOCOL_VERSION, ServerMessage, VersionInfo};

use super::*;
use crate::{
    Connector, ProxyOperation, ProxyRequest, SshConnection, SshConnector, SshMux,
    ssh_transport_profile,
};

#[test]
fn changing_an_included_destination_selects_new_ssh_profiles() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    let included = directory.path().join("target.conf");
    fs::write(&config, format!("Include \"{}\"\n", included.display()))?;
    fs::write(&included, "Host zess-test\n  HostName 192.0.2.1\n")?;
    let mut target =
        SshTarget::new("zess-test".into()).with_bootstrap_cache(directory.path().join("cache"));
    target.config_file = Some(config);
    let program = Path::new("zess");
    let old_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let old_cache = BootstrapCache::new(&target, &SystemProcessRunner)?.unwrap();

    fs::write(&included, "Host zess-test\n  HostName 192.0.2.2\n")?;
    let new_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let new_cache = BootstrapCache::new(&target, &SystemProcessRunner)?.unwrap();
    assert_ne!(old_transport, new_transport);
    assert_ne!(old_cache.0, new_cache.0);
    Ok(())
}

#[test]
fn changing_a_nested_jump_destination_selects_new_ssh_profiles() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    let included = directory.path().join("jumps.conf");
    fs::write(
        &config,
        format!(
            "Include \"{}\"\n\
             Host target\n HostName 192.0.2.1\n ProxyJump deploy@front:2222,relay\n\
             Host relay\n HostName 192.0.2.2\n ProxyJump unused\n\
             Host front\n HostName 192.0.2.3\n\
             Match originalhost front user deploy\n ProxyJump ingress\n",
            included.display(),
        ),
    )?;
    fs::write(&included, "Host ingress\n HostName 192.0.2.4\n")?;
    let mut target =
        SshTarget::new("target".into()).with_bootstrap_cache(directory.path().join("cache"));
    target.config_file = Some(config);
    let program = Path::new("zess");

    let mut destination = ProcessSpec::new("ssh");
    destination
        .args(["-G", "-T", "-o", "ClearAllForwardings=yes", "-F"])
        .arg(target.config_file.as_ref().unwrap())
        .arg(&target.host);
    let original = SystemProcessRunner.output(&destination, None, &target)?;
    assert!(original.status.success());
    let old_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let old_cache = BootstrapCache::new(&target, &SystemProcessRunner)?.unwrap();

    fs::write(&included, "Host ingress\n HostName 192.0.2.5\n")?;
    let updated = SystemProcessRunner.output(&destination, None, &target)?;
    assert!(updated.status.success());
    assert_eq!(original.stdout, updated.stdout);
    let new_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let new_cache = BootstrapCache::new(&target, &SystemProcessRunner)?.unwrap();
    assert_ne!(old_transport, new_transport);
    assert_ne!(old_cache.0, new_cache.0);
    Ok(())
}

#[test]
fn jump_routes_that_require_expansion_use_isolated_transports_without_a_bootstrap_cache()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    fs::write(&config, "Host target\n ProxyJump gate-%h\n")?;
    let mut target =
        SshTarget::new("target".into()).with_bootstrap_cache(directory.path().join("cache"));
    target.config_file = Some(config);
    let program = Path::new("zess");

    let first = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let second = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    assert_ne!(first, second);
    assert!(BootstrapCache::new(&target, &SystemProcessRunner)?.is_none());
    Ok(())
}

struct LocalShellRunner<'a> {
    home: &'a Path,
    probes: AtomicUsize,
    launches: AtomicUsize,
}

impl LocalShellRunner<'_> {
    fn shell(&self, ssh: &ProcessSpec) -> ProcessSpec {
        let mut command = ProcessSpec::new("/bin/sh");
        command
            .arg("-c")
            .arg(ssh.args.last().unwrap())
            .env("HOME", self.home)
            .env("PATH", self.home.join("bin"));
        command
    }
}

impl ProcessRunner for LocalShellRunner<'_> {
    fn output(
        &self,
        ssh: &ProcessSpec,
        input: Option<&[u8]>,
        cancellation: &dyn Cancellation,
    ) -> Result<Output, ProcessError> {
        if ssh.args.first().is_some_and(|arg| arg == "-G") {
            let mut configuration = ProcessSpec::new("/bin/sh");
            configuration.args(["-c", "printf 'hostname test-host\\n'"]);
            return SystemProcessRunner.output(&configuration, None, cancellation);
        }
        self.probes.fetch_add(1, Ordering::Relaxed);
        SystemProcessRunner.output(&self.shell(ssh), input, cancellation)
    }

    fn spawn(&self, ssh: &ProcessSpec) -> Result<OwnedProcess, ProcessError> {
        self.launches.fetch_add(1, Ordering::Relaxed);
        SystemProcessRunner.spawn(&self.shell(ssh))
    }
}

fn install_local_server(home: &Path) -> Result<PathBuf> {
    let tools = home.join("bin");
    fs::create_dir(&tools)?;
    std::os::unix::fs::symlink("/bin/sh", tools.join("sh"))?;
    let uname = tools.join("uname");
    fs::write(
        &uname,
        b"#!/bin/sh\ncase $1 in -s) echo Linux;; -m) echo x86_64;; esac\n",
    )?;
    fs::set_permissions(&uname, fs::Permissions::from_mode(0o700))?;

    let cargo = home.join(".cargo/bin");
    fs::create_dir_all(&cargo)?;
    let server = cargo.join("zess");
    let hello = serde_json::to_string(&ServerMessage::Hello {
        version: VersionInfo::new("test-proxy"),
    })?;
    fs::write(
        &server,
        format!(
            "#!/bin/sh\nIFS= read -r hello\nprintf '%s\\n' '{hello}'\nIFS= read -r operation\nprintf '%s\\n' '{{\"status\":\"ready\",\"session_id\":\"test-session\"}}'\n"
        ),
    )?;
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700))?;
    Ok(server)
}

fn connect_to_local_server(
    home: &Path,
) -> (Result<SshConnection, ConnectionError>, (usize, usize)) {
    let mut connector = SshConnector {
        target: SshTarget::new("test-host".to_owned()).with_bootstrap_cache(home.join("cache")),
        bootstrap: Arc::new(InstalledSshBootstrap),
        runner: LocalShellRunner {
            home,
            probes: AtomicUsize::new(0),
            launches: AtomicUsize::new(0),
        },
        request: ProxyRequest::new(ProxyOperation::Status),
    };
    let connection = connector.connect();
    let probes = connector.runner.probes.into_inner();
    let launches = connector.runner.launches.into_inner();
    (connection, (probes, launches))
}

#[test]
fn cached_platform_skips_ssh_probes_until_the_installation_is_missing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path();
    let server = install_local_server(home)?;
    let (cold, commands) = connect_to_local_server(home);
    assert_eq!(cold?.session_id(), Some("test-session"));
    assert_eq!(commands, (2, 1));

    let (warm, commands) = connect_to_local_server(home);
    assert_eq!(warm?.session_id(), Some("test-session"));
    assert_eq!(commands, (0, 1));

    fs::remove_file(server)?;
    let (missing, commands) = connect_to_local_server(home);
    assert!(matches!(
        missing, Err(error) if error.to_string().contains("Zess was not found on the remote host")
    ));
    assert_eq!(commands, (2, 1));
    Ok(())
}

#[test]
fn failed_ssh_connection_clears_the_cached_platform() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path();
    let server = install_local_server(home)?;
    let original = fs::read(&server)?;
    let cache = home.join("cache");
    let (cold, _) = connect_to_local_server(home);
    assert_eq!(cold?.session_id(), Some("test-session"));
    assert_eq!(fs::read_dir(&cache)?.count(), 1);

    fs::write(
        &server,
        b"#!/bin/sh\nIFS= read -r hello\nprintf 'invalid proxy hello\\n'\n",
    )?;
    let (failed, commands) = connect_to_local_server(home);
    assert!(matches!(
        failed, Err(error) if error.to_string().contains("decode remote proxy handshake")
    ));
    assert_eq!(commands, (0, 1));
    assert_eq!(fs::read_dir(&cache)?.count(), 0);

    fs::write(server, original)?;
    let (retried, commands) = connect_to_local_server(home);
    assert_eq!(retried?.session_id(), Some("test-session"));
    assert_eq!(commands, (2, 1));
    Ok(())
}

fn mux_server(path: &Path, version: VersionInfo) -> Result<()> {
    let hello = serde_json::json!({ "mux_version": 1, "version": version });
    fs::write(
        path,
        format!("#!/bin/sh\nIFS= read -r hello\nprintf '%s\\n' '{hello}'\nIFS= read -r frame\n"),
    )?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn connect_to_local_mux(
    target: &SshTarget,
    home: &Path,
) -> (Result<SshMux, ConnectionError>, (usize, usize)) {
    let runner = LocalShellRunner {
        home,
        probes: AtomicUsize::new(0),
        launches: AtomicUsize::new(0),
    };
    let connection = SshMux::connect(target, &InstalledSshBootstrap, &runner);
    (
        connection,
        (runner.probes.into_inner(), runner.launches.into_inner()),
    )
}

#[test]
fn new_mux_transport_refreshes_cache_from_the_validated_remote_hello() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path();
    let server = install_local_server(home)?;
    let target = SshTarget::new("test-host".to_owned()).with_bootstrap_cache(home.join("cache"));
    let runner = LocalShellRunner {
        home,
        probes: AtomicUsize::new(0),
        launches: AtomicUsize::new(0),
    };
    let cache = BootstrapCache::new(&target, &runner)?.unwrap();

    let first = VersionInfo::new("first-remote-build");
    mux_server(&server, first.clone())?;
    let (connection, commands) = connect_to_local_mux(&target, home);
    drop(connection?);
    assert_eq!(commands, (2, 1));
    let record = cache.read().context("missing first SSH bootstrap record")?;
    assert_eq!(record.candidate.platform, ServerTarget::LinuxX86_64);
    assert!(matches!(record.candidate.source, InstallationSource::Cargo));
    assert_eq!(record.hello, first);
    assert_eq!(record.mux_version, Some(1));

    let updated = VersionInfo::new("updated-remote-build");
    mux_server(&server, updated.clone())?;
    let (connection, commands) = connect_to_local_mux(&target, home);
    drop(connection?);
    assert_eq!(commands, (0, 1));
    assert_eq!(cache.read().unwrap().hello, updated);

    mux_server(
        &server,
        VersionInfo {
            protocol_version: PROTOCOL_VERSION + 1,
            build_id: "incompatible-remote-build".into(),
        },
    )?;
    let (connection, commands) = connect_to_local_mux(&target, home);
    assert!(
        matches!(connection, Err(error) if format!("{error:#}").contains("incompatible-remote-build"))
    );
    assert_eq!(commands, (0, 1));
    assert!(!cache.0.exists());
    Ok(())
}

#[test]
fn mux_reprobes_the_installed_source_after_cached_cargo_disappears() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = directory.path();
    let cargo = install_local_server(home)?;
    let target = SshTarget::new("test-host".to_owned()).with_bootstrap_cache(home.join("cache"));
    let runner = LocalShellRunner {
        home,
        probes: AtomicUsize::new(0),
        launches: AtomicUsize::new(0),
    };
    let cache = BootstrapCache::new(&target, &runner)?.unwrap();
    mux_server(&cargo, VersionInfo::new("cargo-build"))?;
    let (connection, _) = connect_to_local_mux(&target, home);
    drop(connection?);

    fs::remove_file(cargo)?;
    let path_build = VersionInfo::new("path-build");
    mux_server(&home.join("bin/zess"), path_build.clone())?;
    let (connection, commands) = connect_to_local_mux(&target, home);
    drop(connection?);
    assert_eq!(commands, (2, 2));
    let record = cache.read().context("missing PATH bootstrap record")?;
    assert!(matches!(record.candidate.source, InstallationSource::Path));
    assert_eq!(record.hello, path_build);

    let (connection, commands) = connect_to_local_mux(&target, home);
    drop(connection?);
    assert_eq!(commands, (0, 1));
    Ok(())
}

fn package(directory: &std::path::Path) -> Vec<u8> {
    let source = directory.join("package");
    std::fs::create_dir_all(source.join("lib")).unwrap();
    std::fs::write(source.join("zess"), b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(source.join("patchelf"), b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(
        source.join("patchelf"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::write(source.join("lib/ld-linux-x86-64.so.2"), b"loader").unwrap();
    let archive = directory.join("server.tar.gz");
    assert!(
        Command::new("tar")
            .args([
                "-czf",
                archive.to_str().unwrap(),
                "-C",
                source.to_str().unwrap(),
                "."
            ])
            .status()
            .unwrap()
            .success()
    );
    std::fs::read(archive).unwrap()
}

fn install_command(home: &std::path::Path, bytes: &[u8]) -> std::process::Child {
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Command::new("sh")
        .args([
            "-c",
            &RemotePlatform::new(ServerTarget::LinuxX86_64).install(&hash, bytes.len()),
        ])
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap()
}

fn wait_for_exit(child: &mut std::process::Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("installation did not finish");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn installs(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".cache/zess/servers").join(zess_build::version())
}

#[test]
fn installation_finishes_when_all_bytes_arrive_without_stdin_eof() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = package(directory.path());
    let mut child = install_command(directory.path(), &bytes);
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
    wait_for_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(installs(directory.path()).join("current/zess").exists());
    drop(stdin);
}

#[test]
fn truncated_upload_removes_its_staging_directory() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = package(directory.path());
    let mut child = install_command(directory.path(), &bytes);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&bytes[..bytes.len() / 2])
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("server upload truncated"));
    assert_eq!(
        std::fs::read_dir(installs(directory.path()))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn cancelled_upload_removes_only_its_staging_directory() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = package(directory.path());
    let base = installs(directory.path());
    let existing = base.join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("keep"), b"existing session").unwrap();
    let mut child = install_command(directory.path(), &bytes);
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&bytes[..bytes.len() / 2]).unwrap();
    stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_dir(&base).unwrap().count() < 2 {
        assert!(Instant::now() < deadline, "installation did not start");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        Command::new("sh")
            .args(["-c", &format!("kill -TERM -- -{}", child.id())])
            .status()
            .unwrap()
            .success()
    );
    wait_for_exit(&mut child);
    assert!(!child.wait().unwrap().success());
    assert_eq!(
        std::fs::read(existing.join("keep")).unwrap(),
        b"existing session"
    );
    assert_eq!(std::fs::read_dir(base).unwrap().count(), 1);
    drop(stdin);
}
