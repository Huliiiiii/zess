use super::*;

#[test]
fn unsaved_changes_require_force_before_replacing_the_session() {
    let server = Server::new();
    let (mut client, _) = attach(&server, "restart-test");
    let document = focused_document(&mut client);
    document_receipt(&mut client, &insert_at_start(&document, "x"), "applied");
    let before = server.status();
    assert_eq!(before["modified"], true);
    assert_eq!(before["attached"], true);
    let arguments = [
        "session",
        "restart",
        "--socket",
        server.socket.to_str().unwrap(),
    ];
    let rejected = server.command(&arguments);
    assert!(!rejected.status.success());
    assert_eq!(
        String::from_utf8_lossy(&rejected.stderr),
        "Restart creates a fresh session; open buffers, layout and undo history are reset.\nError: unsaved buffers; save them first or use --force to discard them\n"
    );
    assert_eq!(server.status()["pid"], before["pid"]);
    assert_eq!(server.status()["modified"], true);

    let restarted = server.command(&[
        "session",
        "restart",
        "--socket",
        server.socket.to_str().unwrap(),
        "--force",
    ]);
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let after = server.status();
    assert_ne!(after["pid"], before["pid"]);
    assert_eq!(after["modified"], false);
    assert_eq!(after["attached"], false);
    assert_eq!(after["workspace"], before["workspace"]);
    assert_eq!(
        fs::read_to_string(server.workspace.join("saved.txt")).unwrap(),
        "saved\n"
    );
}

#[test]
fn restarting_by_id_uses_the_original_workspace() {
    let server = Server::new();
    let mut pid = server.status()["pid"].clone();
    for _ in 0..2 {
        let output = server.command(&["session", "restart", "0123456789abcdef"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status = server.status();
        assert_ne!(status["pid"], pid);
        assert_eq!(
            status["workspace"].as_str().unwrap(),
            server.workspace.to_str().unwrap()
        );
        assert_eq!(status["attached"], false);
        pid = status["pid"].clone();
    }
}

#[test]
fn restarting_a_relative_socket_preserves_its_location() {
    let server = Server::with_socket(|_| Some(PathBuf::from("relative.sock")));
    let before = server.status();
    let restarted = server.command(&["session", "restart", "--socket", "relative.sock"]);
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let after = server.status();
    assert_ne!(after["pid"], before["pid"]);
    assert_eq!(after["workspace"], before["workspace"]);
    assert!(!server.workspace.join("relative.sock").exists());
}
