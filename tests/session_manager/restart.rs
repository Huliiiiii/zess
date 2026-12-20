use super::*;

#[test]
fn restarting_does_not_spawn_a_replacement_when_process_cannot_be_watched() {
    let server = Server::new();
    server.start();
    server.daemons.reject_watch.store(true, Ordering::Relaxed);
    let error = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 1);
    server.daemons.reject_watch.store(false, Ordering::Relaxed);
}

#[test]
fn restarting_replaces_the_daemon_and_preserves_the_workspace_endpoint() {
    let server = Server::new();
    let before = server.start();
    let after = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap();
    assert_ne!(after.pid, before.pid);
    assert_ne!(after.server_instance, before.server_instance);
    assert_eq!(after.workspace, before.workspace);
    assert_eq!(after.endpoint, before.endpoint);
    assert_eq!(server.daemons.spawns.load(Ordering::Relaxed), 2);
}

#[test]
fn operations_by_session_id_reject_a_replacement_at_the_same_endpoint() {
    let server = Server::new();
    let original = server.start();
    let target = server.manager.resolve(&original.session_id.0).unwrap();

    let replacement = server
        .manager
        .restart(&server.endpoint, None, Some(&server.config), false)
        .unwrap();
    assert_ne!(replacement.session_id, original.session_id);

    let unavailable = format!("session {} is no longer available", original.session_id.0);
    let error = server.manager.stop_target(&target, true).unwrap_err();
    assert_eq!(error.to_string(), unavailable);
    let error = server
        .manager
        .restart_target(
            &target,
            Some(&server.workspace),
            Some(&server.config),
            true,
            Some(&original.session_id.0),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), unavailable);
    let current = server.manager.inspect(&server.endpoint).unwrap();
    assert_eq!(current.session_id, replacement.session_id);
}
