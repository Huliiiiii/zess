use super::*;
use zess_protocol::PluginCall;

#[test]
fn plugin_writes_require_the_published_session_and_instance() -> Result<()> {
    let server = Server::start("keep");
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

    let add = |session_id, expected_instance| -> Result<ServerMessage> {
        let (mut stream, mut reader) = server.connect();
        hello(&mut stream, &mut reader);
        framing::write(
            &mut stream,
            &ClientMessage::PluginCall {
                expected_instance,
                call: PluginCall {
                    session_id,
                    namespace: "review".into(),
                    args: vec!["add".into()],
                    stdin: Some(
                        serde_json::json!({
                            "source": {"kind": "worktree", "path": "file.rs"},
                            "start_line": 1, "end_line": 1, "code": "let x = 1;",
                            "body": "Is this used?", "model": "test", "role": "reviewer"
                        })
                        .to_string(),
                    ),
                },
            },
        )?;
        let result = receive(&mut reader);
        assert!(reader.fill_buf()?.is_empty());
        Ok(result)
    };

    assert!(matches!(
        add(SessionId("stale".into()), server_instance.clone())?,
        ServerMessage::Rejected { .. }
    ));
    assert!(matches!(
        add(session_id.clone(), ServerInstanceId("stale".into()))?,
        ServerMessage::Rejected { .. }
    ));
    let ServerMessage::PluginResult { value } = add(session_id, server_instance)? else {
        panic!("the current session must accept the call after the handshake");
    };
    assert_eq!(value, serde_json::json!({"id": "C1", "sequence": 1}));
    Ok(())
}
