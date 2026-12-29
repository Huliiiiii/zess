use super::*;
use zess_protocol::plugin;

struct FailedRead;

impl Read for FailedRead {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("producer stopped"))
    }
}

#[test]
fn plugin_writes_require_the_published_session_and_instance() -> Result<()> {
    let mut server = Server::start("keep");
    let (mut stream, mut reader) = server.connect();
    framing::write(&mut stream, &ClientMessage::Status)?;
    let ServerMessage::Status {
        session_id,
        server_instance,
        ..
    } = receive(&mut reader)
    else {
        panic!("the session must advertise its identity");
    };

    let open = |session_id, expected_instance| -> Result<Option<UnixStream>> {
        let (mut stream, mut reader) = server.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::PluginCall {
                expected_instance,
                session_id,
            },
        )?;
        match receive(&mut reader) {
            ServerMessage::PluginReady => Ok(Some(stream)),
            ServerMessage::Rejected { .. } => Ok(None),
            _ => panic!("expected the server to check the plugin target"),
        }
    };

    assert!(open(SessionId("stale".into()), server_instance.clone())?.is_none());
    assert!(open(session_id.clone(), ServerInstanceId("stale".into()))?.is_none());

    let command = plugin::Command {
        namespace: "review".into(),
        args: vec!["add".into()],
        stdin: true,
        json: true,
    };
    let input = serde_json::json!({
        "source": {"kind": "worktree", "path": "file.rs"},
        "start_line": 1, "end_line": 1, "code": "let x = 1;",
        "body": "Is this used?", "model": "test", "role": "reviewer"
    })
    .to_string();

    // A complete JSON value is still an incomplete upload if the producer
    // fails on the next read. The following add must receive the first ID.
    let mut interrupted = open(session_id.clone(), server_instance.clone())?.unwrap();
    let incomplete = input.as_bytes().chain(FailedRead);
    assert!(
        plugin::call(
            &mut interrupted,
            &command,
            incomplete,
            std::io::sink(),
            std::io::sink()
        )
        .is_err()
    );
    interrupted.shutdown(Shutdown::Write)?;
    std::io::copy(&mut interrupted, &mut std::io::sink())?;

    // A second producer can stall without preventing another management
    // call from completing. Stopping the session must release the upload.
    let mut stalled = open(session_id.clone(), server_instance.clone())?.unwrap();
    let stream = open(session_id, server_instance)?.unwrap();
    let mut output = Vec::new();
    assert_eq!(
        plugin::call(
            stream,
            &command,
            input.as_bytes(),
            &mut output,
            std::io::sink()
        )?,
        plugin::Outcome::Completed,
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output)?,
        serde_json::json!({"id": "C1", "sequence": 1})
    );
    stop_test_server(&server.socket)?;
    server.thread.take().unwrap().join().unwrap()?;
    assert_eq!(stalled.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn truncated_plugin_output_fails_even_after_a_complete_json_value() -> Result<()> {
    let (stream, mut peer) = UnixStream::pair()?;
    let command = plugin::Command {
        namespace: "example".into(),
        args: vec!["read".into()],
        stdin: false,
        json: true,
    };
    let mut reply = Vec::new();
    plugin::reply(&mut reply, Ok(serde_json::json!({"id": 1})), true)?;
    reply.pop();
    peer.write_all(&reply)?;
    peer.shutdown(Shutdown::Write)?;

    let mut output = Vec::new();
    let error = plugin::call(
        stream,
        &command,
        std::io::empty(),
        &mut output,
        std::io::sink(),
    )
    .expect_err("a truncated terminator must not commit a streamed response");
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(output, b"{\"id\":1}\n");
    Ok(())
}
