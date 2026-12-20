use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn named_sessions_share_a_workspace_and_duplicate_names_are_rejected() {
    let server = Server::new();
    let workspace = server.workspace.to_str().unwrap();
    let created = server.command(&[
        "session",
        "new",
        "review",
        "--workspace",
        workspace,
        "--json",
    ]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(created["name"], "review");
    assert_eq!(created["workspace"], workspace);
    assert_ne!(created["pid"], server.child.id());
    let duplicate = server.command(&["session", "new", "review", "--workspace", workspace]);
    assert!(!duplicate.status.success());
    let stopped = server.command(&["session", "stop", "review"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
}

#[test]
fn attaching_to_an_empty_workspace_does_not_create_a_session() {
    let server = Server::new();
    let workspace = server.root.join("empty");
    fs::create_dir(&workspace).unwrap();
    let output = server.command(&[
        "session",
        "attach",
        "--workspace",
        workspace.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no session exists"));
    let list = server.command(&["session", "list", "--json"]);
    let sessions: Vec<Value> = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(sessions.len(), 1);
}

#[test]
fn default_servers_are_discovered_and_can_be_stopped_by_uppercase_id() {
    let mut server = Server::with_socket(|_| None);
    let id = server.socket.file_stem().unwrap().to_str().unwrap();
    assert_eq!(id.len(), 16);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(
        fs::metadata(server.socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&server.socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let listed = server.command(&["session", "list"]);
    assert!(listed.status.success());
    let listing = String::from_utf8(listed.stdout).unwrap();
    let mut lines = listing.lines();
    assert_eq!(
        lines.next().unwrap(),
        "NAME\tID\tSESSION\tVERSION\tPID\tCLIENT\tMODIFIED\tWORKSPACE"
    );
    let entries = lines.collect::<Vec<_>>();
    assert_eq!(entries.len(), 1, "{listing}");
    let fields = entries[0].split('\t').collect::<Vec<_>>();
    assert_eq!(fields[1], id);
    assert_eq!(fields[3], server.status()["build_id"].as_str().unwrap());
    assert_eq!(fields[4], server.child.id().to_string());
    assert_eq!(fields[7], server.workspace.to_str().unwrap());
    let stopped = server.command(&["session", "stop", &id.to_ascii_uppercase()]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "stopped server did not exit");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    assert!(!server.socket.exists());
}
