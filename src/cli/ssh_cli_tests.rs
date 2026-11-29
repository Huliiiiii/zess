use anyhow::{Result, bail};

use super::{parse_ssh_command, remote::RemoteSelection};

#[test]
fn ssh_defaults_to_the_remote_current_directory() -> Result<()> {
    let command = parse_ssh_command(["work"].map(str::to_owned).into_iter())?;
    assert_eq!(command.target.host, "work");
    assert!(matches!(
        command.selection,
        RemoteSelection::Workspace { workspace, config: None, attach_only: false }
            if workspace == "."
    ));
    assert_eq!(command.files, Vec::<std::path::PathBuf>::new());
    Ok(())
}

#[test]
fn ssh_preserves_remote_workspace_config_and_file_paths() -> Result<()> {
    let config = r"C:\Users\Alice\settings folder\init.w";
    let file = r"src\main file.rs";
    for directory in [r"C:\Users\Alice\project folder", "~/项目 with space"] {
        let command = parse_ssh_command(
            [
                "--ssh-port",
                "2222",
                "--ssh-identity",
                "/local/private key",
                "--ssh-config",
                "/local/ssh config",
                "--ssh-jump",
                "gateway",
                "--config",
                config,
                "alice@host",
                directory,
                "--",
                file,
                "--help",
                "ssh://example/path",
            ]
            .map(str::to_owned)
            .into_iter(),
        )?;
        let target = command.target;
        assert_eq!(target.host, "host");
        assert_eq!(target.user.as_deref(), Some("alice"));
        assert_eq!(target.port, Some(2222));
        assert_eq!(
            target
                .identity_file
                .as_deref()
                .and_then(|path| path.to_str()),
            Some("/local/private key")
        );
        assert_eq!(
            target.config_file.as_deref().and_then(|path| path.to_str()),
            Some("/local/ssh config")
        );
        assert_eq!(target.jump_host.as_deref(), Some("gateway"));
        assert!(matches!(
            command.selection,
            RemoteSelection::Workspace { workspace, config: Some(path), attach_only: false }
                if workspace == directory && path == config
        ));
        assert_eq!(
            command
                .files
                .iter()
                .map(|path| path.to_str())
                .collect::<Vec<_>>(),
            [Some(file), Some("--help"), Some("ssh://example/path")]
        );
    }
    Ok(())
}

#[test]
fn ssh_uses_an_explicit_session_selector_verbatim() -> Result<()> {
    let command = parse_ssh_command(
        ["host", "--session", "team/review", "--", "notes"]
            .map(str::to_owned)
            .into_iter(),
    )?;
    assert!(
        matches!(command.selection, RemoteSelection::Session(selector) if selector == "team/review")
    );
    assert_eq!(command.files.len(), 1);
    assert_eq!(command.files[0].to_str(), Some("notes"));
    Ok(())
}

#[test]
fn ssh_accepts_a_new_session_name_with_or_without_a_workspace() -> Result<()> {
    for (selectors, directory, config) in [
        (&["--new", "team/review"][..], ".", None),
        (
            &["--new", "team/review", "project with spaces"],
            "project with spaces",
            None,
        ),
        (
            &["~/project", "--new", "team/review", "--config", "init.w"],
            "~/project",
            Some("init.w"),
        ),
    ] {
        let command = parse_ssh_command(
            ["host"]
                .into_iter()
                .chain(selectors.iter().copied())
                .chain(["--", "--notes"])
                .map(str::to_owned),
        )?;
        assert!(matches!(
            command.selection,
            RemoteSelection::NewSession { name, workspace, config: path }
                if name == "team/review" && workspace == directory && path.as_deref() == config
        ));
        assert_eq!(command.files[0].to_str(), Some("--notes"));
    }
    Ok(())
}

#[test]
fn ssh_rejects_ambiguous_or_missing_selectors() -> Result<()> {
    for (arguments, expected) in [
        (&[][..], "usage: zess ssh"),
        (&["host", "directory", "file"], "put file paths after --"),
        (
            &["host", "directory", "--session", "review"],
            "select a remote workspace directory or use --session",
        ),
        (
            &["host", "--session", "review", "--config", "init.w"],
            "--config cannot be used with --session",
        ),
        (
            &["host", "--session", "review", "--session", "main"],
            "select a session once",
        ),
        (
            &["host", "--session", "--", "notes"],
            "--session needs a name or ID",
        ),
        (
            &["host", "--session", "review", "--new", "main"],
            "--new cannot be used with --session",
        ),
        (
            &["host", "--new", "--", "notes"],
            "--new needs a session name",
        ),
        (&["host", "--new", ""], "--new needs a session name"),
        (
            &["host", "--new", "review", "--new", "main"],
            "specify --new once",
        ),
    ] {
        let Err(error) = parse_ssh_command(arguments.iter().map(|argument| (*argument).to_owned()))
        else {
            bail!("unexpectedly accepted {arguments:?}");
        };
        assert!(
            error.to_string().contains(expected),
            "{arguments:?}: {error}"
        );
    }
    Ok(())
}
