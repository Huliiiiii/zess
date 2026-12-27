use super::{Command, parse};
use anyhow::Result;

#[test]
fn plugin_arguments_after_the_namespace_are_forwarded_verbatim() -> Result<()> {
    let command = parse(
        [
            "session",
            "call",
            "--session",
            "session-42",
            "--ssh",
            "dev",
            "--json",
            "--stdin",
            "example",
            "--session",
            "other",
            "--help",
            "a b",
            "--",
        ]
        .map(str::to_owned)
        .into(),
    )?;
    let Command::SessionCall {
        session_id,
        target: Some(target),
        json: true,
        stdin: true,
        namespace,
        args,
    } = command
    else {
        panic!("expected a remote plugin call with JSON output and stdin");
    };
    assert_eq!(session_id.0, "session-42");
    assert_eq!(target.host, "dev");
    assert_eq!(namespace, "example");
    assert_eq!(args, ["--session", "other", "--help", "a b", "--"]);
    Ok(())
}

#[test]
fn plugin_calls_require_one_explicit_session() {
    for arguments in [
        &["session", "call", "example", "list"][..],
        &[
            "session",
            "call",
            "--session",
            "first",
            "--session",
            "other",
            "example",
        ],
    ] {
        assert!(parse(arguments.iter().map(|arg| (*arg).to_owned()).collect()).is_err());
    }
}
