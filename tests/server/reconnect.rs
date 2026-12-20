use super::*;

#[test]
fn replaying_a_document_edit_after_reconnect_saves_it_once() {
    let server = Server::new();
    let (mut client, first) = attach(&server, "reconnect");
    let document = focused_document(&mut client);
    let request = insert_at_start(&document, "x");
    let original_receipt = document_receipt(&mut client, &request, "applied");
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.status()["attached"] == true {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let (mut client, second) = attach(&server, "reconnect");
    assert_eq!(second["server_instance"], first["server_instance"]);
    let replay_receipt = document_receipt(&mut client, &request, "applied");
    assert_eq!(replay_receipt, original_receipt);
    save_document(&mut client, &replay_receipt);
    assert_eq!(
        fs::read_to_string(server.workspace.join("saved.txt")).unwrap(),
        "xsaved\n"
    );
}

#[test]
fn replacing_a_crashed_server_starts_a_new_document_edit_sequence() {
    let mut server = Server::new();
    let (mut client, first) = attach(&server, "crash-reconnect");
    let document = focused_document(&mut client);
    document_receipt(&mut client, &insert_at_start(&document, "x"), "applied");
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    drop(client);
    server.child = server
        .cli()
        .args(["server", "--workspace"])
        .arg(&server.workspace)
        .arg("--socket")
        .arg(&server.socket)
        .args(["--", "saved.txt"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if UnixStream::connect(&server.socket).is_ok() {
            break;
        }
        assert!(server.child.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let (mut client, second) = attach(&server, "crash-reconnect");
    assert_ne!(second["server_instance"], first["server_instance"]);
    let document = focused_document(&mut client);
    assert_eq!(document["text"], "saved\n");
    let receipt = document_receipt(&mut client, &insert_at_start(&document, "y"), "applied");
    save_document(&mut client, &receipt);
    assert_eq!(
        fs::read_to_string(server.workspace.join("saved.txt")).unwrap(),
        "ysaved\n"
    );
}

#[test]
fn a_rejected_attached_client_does_not_prevent_the_next_attachment() {
    let server = Server::new();
    let (mut client, _) = attach(&server, "rejected");
    send(
        client.get_mut(),
        &json!({"type": "resync", "session_id": "different-session", "state_revision": 0}),
    );
    loop {
        if receive(&mut client)["type"] == "rejected" {
            break;
        }
    }
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.status()["attached"] == true {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let (mut client, _) = attach(&server, "replacement");
    assert_eq!(focused_document(&mut client)["text"], "saved\n");
}
