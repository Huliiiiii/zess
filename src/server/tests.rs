use zess_ipc::Listener;
use zess_protocol::{PROTOCOL_VERSION, Retriable};

use super::*;

fn reply_to_status(listener: &Listener) -> Result<()> {
    let timeout = Duration::from_secs(5);
    let stream = listener.accept_timeout(timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    let mut reader = BufReader::new(stream);
    let frame = framing::read(&mut reader, 1024)?.expect("the manager must probe status");
    assert!(matches!(framing::decode(&frame)?, ClientMessage::Status));
    framing::write(
        reader.get_mut(),
        &ServerMessage::Status {
            version: VersionInfo {
                protocol_version: PROTOCOL_VERSION + 1,
                build_id: "newer-build".into(),
            },
            session_id: SessionId("newer-session".into()),
            name: Some("newer".into()),
            server_instance: ServerInstanceId("newer-instance".into()),
            state_revision: 0,
            pid: std::process::id(),
            workspace: std::env::current_dir()?.to_string_lossy().into_owned(),
            attached: false,
            modified: false,
            pending: false,
            stop_for_replacement: false,
            prepare_restart: false,
        },
    )?;
    Ok(())
}

#[test]
fn inspecting_and_connecting_reject_a_stale_session_id() -> Result<()> {
    let root = tempfile::tempdir()?;
    let endpoint = SocketPath::from(root.path().join("0123456789abcdef.sock"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let manager = SessionManager::native();
    let worker = thread::spawn(move || -> Result<()> {
        reply_to_status(&listener)?;
        reply_to_status(&listener)?;
        reply_to_status(&listener)
    });

    let stale = SessionTarget::Instance {
        endpoint: endpoint.clone(),
        id: SessionId("old-session".into()),
    };
    assert!(manager.inspect_target(&stale).is_err());
    let error = manager
        .connect_selected(&stale)
        .err()
        .expect("the selected session has been replaced");
    assert!(!error.is_retriable());

    let current = SessionTarget::Instance {
        endpoint,
        id: SessionId("newer-session".into()),
    };
    assert_eq!(
        manager.inspect_target(&current)?.session_id.0,
        "newer-session"
    );
    worker.join().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn opening_a_session_with_an_unknown_management_contract_preserves_the_session() -> Result<()> {
    let root = tempfile::tempdir()?;
    let endpoint = SocketPath::from(root.path().join("0123456789abcdef.sock"));
    let listener = NativeLocalIpc.bind(&endpoint)?;
    let manager = SessionManager::native();
    let worker = thread::spawn(move || -> Result<()> {
        reply_to_status(&listener)?;
        let timeout = Duration::from_secs(5);
        let stream = listener.accept_timeout(timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        assert!(framing::read(&mut BufReader::new(stream), 1024)?.is_none());
        Ok(())
    });

    let target = SessionTarget::Instance {
        endpoint,
        id: SessionId("newer-session".into()),
    };
    let opened = manager.connect_or_replace_selected(&target, None, |_| {
        panic!("an unknown management contract does not permit replacement")
    });
    let error = opened
        .err()
        .expect("unknown management contract must be rejected");
    let cause = error.into_cause();
    let mismatch = cause
        .downcast_ref::<zess_protocol::ProtocolMismatch>()
        .unwrap();
    assert_eq!(mismatch.actual.protocol_version, PROTOCOL_VERSION + 1);
    worker.join().unwrap()
}
