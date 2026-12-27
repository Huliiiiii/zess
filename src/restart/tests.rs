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
