use super::*;

#[test]
fn restart_keeps_unsaved_edits_in_memory_until_a_forced_restart_discards_them() {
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
    assert_eq!(server.status()["pid"], before["pid"]);
    send(client.get_mut(), &json!({"type": "detach"}));
    receive_type(&mut client, "detached");

    let restarted = server.command(&arguments);
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    assert_eq!(server.status()["modified"], true);
    let (mut next, _) = attach(&server, "editor");
    let restored = focused_document(&mut next);
    assert_eq!(restored["text"], "xsaved\n");
    assert_eq!(restored["modified"], true);
    assert_eq!(
        fs::read_to_string(server.workspace.join("saved.txt")).unwrap(),
        "saved\n"
    );
    let failed_stop = server.command(&[
        "session",
        "stop",
        "--socket",
        server.socket.to_str().unwrap(),
    ]);
    assert!(!failed_stop.status.success());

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
    let (mut next, _) = attach(&server, "new-session");
    assert_eq!(focused_document(&mut next)["text"], "saved\n");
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

#[test]
fn failed_replacement_startup_preserves_the_running_server_and_its_document() {
    let server = Server::new();
    let before = server.status();
    fs::remove_file(server.workspace.join("saved.txt")).unwrap();
    let output = server.command(&[
        "session",
        "restart",
        "--socket",
        server.socket.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert_eq!(server.status()["pid"], before["pid"]);
    assert!(
        fs::read_dir(server.socket.parent().unwrap())
            .unwrap()
            .all(|file| {
                !file
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("zess-restart-")
            })
    );
    let (mut client, _) = attach(&server, "original");
    let document = focused_document(&mut client);
    assert_eq!(document["text"], "saved\n");
}
