use std::{
    fs,
    io::BufReader,
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    Server, attach, document_receipt, insert_at_start, receive, receive_type, save_document, send,
};

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn server_in_linked_worktree(executable: &Path) -> Server {
    Server::start(executable, |workspace| {
        let root = workspace.parent().unwrap();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.name", "Zess Tests"]);
        git(root, &["config", "user.email", "zess@example.invalid"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["config", "core.hooksPath", "/dev/null"]);
        git(root, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                workspace.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::write(workspace.join("note.txt"), "content\n").unwrap();
        git(workspace, &["add", "note.txt"]);
        fs::write(workspace.join("note.txt"), "unstaged\n").unwrap();
        None
    })
}

fn wait_for_file_layer(client: &mut BufReader<UnixStream>) -> Value {
    loop {
        let message = receive(client);
        if message["type"] == "command_result" {
            assert_eq!(message["result"]["status"], "pending", "{message}");
        }
        if let Some(action) = message["delta"]["client_actions"]
            .as_array()
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|action| action["kind"]["kind"] == "open_file_layer")
            })
        {
            return action.clone();
        }
    }
}

#[derive(Clone, Copy)]
enum Exit {
    Close,
    ForceClose,
    Disconnect,
}

fn edit_commit_message(argument: &str, exit: Exit) -> Server {
    let server = server_in_linked_worktree(Path::new(env!("CARGO_BIN_EXE_zess")));
    edit_message(&server, argument, exit);
    server
}

fn edit_message(server: &Server, argument: &str, exit: Exit) {
    let (mut client, attached) = attach(server, "commit");
    let snapshot = receive_type(&mut client, "snapshot");
    let view = &snapshot["state"]["views"][0];
    let command = |id, action| json!({"type":"command", "request_id":id, "server_instance":attached["server_instance"], "action":action});
    send(
        client.get_mut(),
        &command(
            1,
            json!({
                "kind":"request",
                "target":{"kind":"view", "view_id":view["view_id"], "buffer_id":view["buffer_id"]},
                "request":{"type":"action", "name":"git", "argument":{"argument":argument}}
            }),
        ),
    );
    let action = wait_for_file_layer(&mut client);
    let buffer_id = &action["kind"]["buffer_id"];
    if matches!(exit, Exit::Close) {
        let (mut other, _) = attach(server, "other");
        let snapshot = receive_type(&mut other, "snapshot");
        let buffers = snapshot["state"]["buffers"].as_array().unwrap();
        assert!(
            buffers
                .iter()
                .any(|buffer| buffer["id"] == view["buffer_id"])
        );
        assert!(!buffers.iter().any(|buffer| buffer["id"] == *buffer_id));
    }

    send(
        client.get_mut(),
        &command(
            2,
            json!({"kind":"acknowledge_client_action", "action_id":action["id"]}),
        ),
    );
    send(
        client.get_mut(),
        &json!({"type":"document", "kind":"read", "buffer_id":buffer_id}),
    );
    let document = receive_type(&mut client, "document");
    let path = server.workspace.join(git(
        &server.workspace,
        &["rev-parse", "--git-path", "COMMIT_EDITMSG"],
    ));
    assert!(!path.starts_with(&server.workspace));
    assert_eq!(document["path"], path.to_str().unwrap());
    let receipt = document_receipt(
        &mut client,
        &insert_at_start(&document, "Add a note\n"),
        "applied",
    );
    save_document(&mut client, &receipt);
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .starts_with("Add a note\n")
    );

    match exit {
        Exit::Close | Exit::ForceClose => {
            let force = matches!(exit, Exit::ForceClose);
            send(
                client.get_mut(),
                &command(
                    3,
                    json!({"kind":"close_page_document", "buffer_id":buffer_id, "force":force}),
                ),
            );
            let reply = receive_type(&mut client, "command_result");
            assert_eq!(reply["request_id"], 3, "{reply}");
            assert_eq!(
                reply["result"]["outcome"]["kind"], "page_document_closed",
                "{reply}"
            );
        }
        Exit::Disconnect => {
            drop(client);
            let deadline = Instant::now() + Duration::from_secs(3);
            while server.status()["attached"] == true {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            (client, _) = attach(server, "commit");
        }
    }
    loop {
        let reply = receive_type(&mut client, "command_result");
        if reply["request_id"] == 1 && reply["result"]["status"] == "completed" {
            assert_eq!(reply["result"]["outcome"]["kind"], "message", "{reply}");
            return;
        }
    }
}

fn assert_only_staged_content_was_committed(server: &Server) {
    assert_eq!(
        git(&server.workspace, &["show", "HEAD:note.txt"]),
        "content"
    );
    assert_eq!(
        fs::read_to_string(server.workspace.join("note.txt")).unwrap(),
        "unstaged\n"
    );
}

#[test]
fn closing_the_message_creates_a_commit_with_the_saved_text() {
    let server = edit_commit_message("commit", Exit::Close);
    assert_only_staged_content_was_committed(&server);
    assert_eq!(
        git(&server.workspace, &["log", "-1", "--format=%B"]),
        "Add a note"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn commit_uses_the_running_server_as_editor_after_its_executable_is_replaced() {
    let installation = tempfile::tempdir().unwrap();
    let executable = installation.path().join("zess");
    fs::copy(env!("CARGO_BIN_EXE_zess"), &executable).unwrap();
    let server = server_in_linked_worktree(&executable);

    let replacement = installation.path().join("replacement");
    fs::write(&replacement, "not an editor").unwrap();
    fs::rename(replacement, executable).unwrap();

    edit_message(&server, "commit", Exit::Close);
    assert_only_staged_content_was_committed(&server);
    assert_eq!(
        git(&server.workspace, &["log", "-1", "--format=%B"]),
        "Add a note"
    );
}

#[test]
fn amending_opens_the_previous_message_and_replaces_the_tip_with_the_saved_text() {
    let server = edit_commit_message("commit --amend", Exit::Close);
    assert_only_staged_content_was_committed(&server);
    assert_eq!(
        git(&server.workspace, &["log", "--format=%B"]),
        "Add a note\ninitial"
    );
}

#[test]
fn forcing_the_message_closed_cancels_the_commit_even_after_saving() {
    let server = edit_commit_message("commit", Exit::ForceClose);
    assert_eq!(
        git(&server.workspace, &["rev-parse", "HEAD"]),
        git(&server.root, &["rev-parse", "HEAD"])
    );
}

#[test]
fn disconnecting_after_saving_the_message_cancels_the_commit() {
    let server = edit_commit_message("commit", Exit::Disconnect);
    assert_eq!(
        git(&server.workspace, &["rev-parse", "HEAD"]),
        git(&server.root, &["rev-parse", "HEAD"])
    );
}
