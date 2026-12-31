use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use super::*;

#[test]
fn a_remote_restart_rejects_an_unencodable_manager_path_before_requesting_shutdown() {
    let entry = Entry {
        workspace: PathBuf::from(OsString::from_vec(vec![0xff])),
        config: None,
        return_to: ReturnTo::SessionManager,
    };
    let route = Route::Remote {
        route: RemoteRoute::from(&zess_remote::SshTarget::new("example".into())),
        config: None,
    };
    let error = route
        .prepare(&entry, &SessionId("original".into()), "terminal")
        .err()
        .expect("the manager workspace must be encodable before restart can be approved");
    assert!(error.is::<serde_json::Error>());
}

#[test]
fn previous_terminals_can_resume_after_the_old_session_exits() {
    let encoded = r#"{"session":{"workspace":"/work","name":"review","config":"/config/init.w"}}"#;
    let TerminalPlan::Legacy { session } = serde_json::from_str(encoded).unwrap() else {
        panic!("a pre-upgrade terminal needs to create its replacement session");
    };
    assert_eq!(session.workspace, std::path::Path::new("/work"));
    assert_eq!(session.name.as_deref(), Some("review"));
    assert_eq!(
        session.config.as_deref(),
        Some(std::path::Path::new("/config/init.w"))
    );
}
