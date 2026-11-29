use std::{
    fs,
    io::{BufReader, Cursor},
    path::Path,
};

use zess_platform::{ProcessRunner, ProcessSpec, SystemProcessRunner};
use zess_protocol::Retriable;

use crate::{
    ProxyOperation, ProxyRequest, SshTarget, read_request, ssh_transport_profile, write_request,
};

#[test]
fn different_ssh_identity_paths_select_different_transport_profiles() {
    let directory = tempfile::tempdir().unwrap();
    let mut target = SshTarget::new("host".into());
    target.config_file = Some("none".into());
    target.identity_file = Some(directory.path().join("first-identity"));
    let program = Path::new("zess");
    let first = ssh_transport_profile(&target, program, &SystemProcessRunner).unwrap();

    target.identity_file = Some(directory.path().join("second-identity"));
    let second = ssh_transport_profile(&target, program, &SystemProcessRunner).unwrap();
    assert_ne!(first, second);
}

#[test]
fn different_ssh_config_paths_select_different_transport_profiles() {
    let directory = tempfile::tempdir().unwrap();
    let first_config = directory.path().join("first-config");
    let second_config = directory.path().join("second-config");
    fs::write(&first_config, "").unwrap();
    fs::write(&second_config, "").unwrap();
    let mut target = SshTarget::new("host".into());
    target.config_file = Some(first_config);
    let program = Path::new("zess");
    let first = ssh_transport_profile(&target, program, &SystemProcessRunner).unwrap();

    target.config_file = Some(second_config);
    let second = ssh_transport_profile(&target, program, &SystemProcessRunner).unwrap();
    assert_ne!(first, second);
}

#[test]
fn invalid_ssh_configuration_fails_before_a_transport_can_be_reused() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    fs::write(&config, "InvalidZessTestOption yes\n")?;
    let mut target = SshTarget::new("host".into());
    target.config_file = Some(config);
    let error = ssh_transport_profile(&target, Path::new("zess"), &SystemProcessRunner)
        .expect_err("invalid OpenSSH configuration cannot identify a transport");
    assert!(!error.is_retriable());
    assert!(
        error
            .to_string()
            .to_ascii_lowercase()
            .contains("invalidzesstestoption")
    );
    Ok(())
}

#[test]
fn a_cyclic_ssh_jump_route_fails_before_transport_reuse() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    fs::write(
        &config,
        "Host first\n HostName 192.0.2.1\n ProxyJump second\n\
         Host second\n HostName 192.0.2.2\n ProxyJump first\n",
    )?;
    let mut target = SshTarget::new("first".into());
    target.config_file = Some(config);
    let error = ssh_transport_profile(&target, Path::new("zess"), &SystemProcessRunner)
        .expect_err("a cyclic OpenSSH route cannot identify a transport");
    assert!(!error.is_retriable());
    assert!(error.to_string().contains("ProxyJump route loops"));
    Ok(())
}

#[test]
fn changing_an_included_destination_selects_a_new_transport_profile() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    let included = directory.path().join("target.conf");
    fs::write(&config, format!("Include \"{}\"\n", included.display()))?;
    fs::write(&included, "Host zess-test\n  HostName 192.0.2.1\n")?;
    let mut target = SshTarget::new("zess-test".into());
    target.config_file = Some(config);
    let program = Path::new("zess");
    let old_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;

    fs::write(&included, "Host zess-test\n  HostName 192.0.2.2\n")?;
    let new_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    assert_ne!(old_transport, new_transport);
    Ok(())
}

#[test]
fn changing_a_nested_jump_destination_selects_a_new_transport_profile() -> anyhow::Result<()> {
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
    let mut target = SshTarget::new("target".into());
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

    fs::write(&included, "Host ingress\n HostName 192.0.2.5\n")?;
    let updated = SystemProcessRunner.output(&destination, None, &target)?;
    assert!(updated.status.success());
    assert_eq!(original.stdout, updated.stdout);
    let new_transport = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    assert_ne!(old_transport, new_transport);
    Ok(())
}

#[test]
fn jump_routes_that_require_expansion_use_isolated_transports() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("config");
    fs::write(&config, "Host target\n ProxyJump gate-%h\n")?;
    let mut target = SshTarget::new("target".into());
    target.config_file = Some(config);
    let program = Path::new("zess");

    let first = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    let second = ssh_transport_profile(&target, program, &SystemProcessRunner)?;
    assert_ne!(first, second);
    Ok(())
}

#[test]
fn remote_workspace_names_are_preserved_as_data() {
    let workspace = "C:\\work tree\\quote'\";$(touch hacked)\\项目";
    let request = ProxyRequest::new(ProxyOperation::Attach {
        workspace: workspace.to_owned(),
        files: vec!["../file".to_owned()],
        config: None,
    });
    let mut bytes = vec![];
    write_request(&mut bytes, &request).unwrap();
    bytes.extend_from_slice(b"protocol bytes\n");
    let mut reader = BufReader::new(Cursor::new(bytes));
    let decoded: ProxyRequest = read_request(&mut reader).unwrap();
    let ProxyOperation::Attach {
        workspace: decoded, ..
    } = decoded.operation
    else {
        panic!("wrong request")
    };
    assert_eq!(decoded, workspace);
    let mut remainder = String::new();
    std::io::Read::read_to_string(&mut reader, &mut remainder).unwrap();
    assert_eq!(remainder, "protocol bytes\n");
}

#[test]
fn ssh_uses_system_configuration_without_tty_or_forwarding() {
    let mut target = SshTarget::new("my-server".to_owned());
    target.config_file = Some("config with spaces".into());
    target.identity_file = Some("identity with spaces".into());
    target.jump_host = Some("jump".to_owned());
    let spec = target.command("zess remote-proxy").unwrap();
    assert_eq!(
        spec.env,
        [] as [(std::ffi::OsString, std::ffi::OsString); 0]
    );
    assert!(matches!(
        spec.console_mode,
        zess_platform::ConsoleMode::Inherit
    ));
    let args: Vec<_> = spec.args.iter().map(|arg| arg.to_str().unwrap()).collect();
    assert_eq!(
        args,
        [
            "-T",
            "-o",
            "ClearAllForwardings=yes",
            "-i",
            "identity with spaces",
            "-F",
            "config with spaces",
            "-J",
            "jump",
            "--",
            "my-server",
            "zess remote-proxy"
        ]
    );
    assert!(
        SshTarget::new("-oProxyCommand=bad".to_owned())
            .command("ignored")
            .is_err()
    );
}

#[test]
fn interactive_ssh_uses_the_askpass_broker_without_a_console() {
    let mut target = SshTarget::new("host".into());
    target.askpass = Some(crate::AskpassConfig {
        program: "helper path".into(),
        endpoint: std::path::PathBuf::from("endpoint path").into(),
    });
    let spec = target.command("remote command").unwrap();
    assert!(matches!(
        spec.console_mode,
        zess_platform::ConsoleMode::Hidden
    ));
    let value = |name: &str| {
        spec.env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_string_lossy().into_owned())
    };
    assert_eq!(value("SSH_ASKPASS").as_deref(), Some("helper path"));
    assert_eq!(value("SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
    assert_eq!(
        value("ZESS_SSH_ASKPASS_ENDPOINT").as_deref(),
        Some("endpoint path")
    );
}
