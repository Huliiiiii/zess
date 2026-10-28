use std::{
    fs,
    io::{self, Cursor, Read},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Value, json};
use zess_ipc::{Listener, ServerId, SocketPath, Stream, framing};

struct SocketFixture {
    root: PathBuf,
    socket: SocketPath,
}

impl SocketFixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "zess-ipc-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let socket = SocketPath::from(root.join("server.sock"));
        Self { root, socket }
    }
}

impl Drop for SocketFixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn server_ids_require_sixteen_hexadecimal_digits() {
    let id = "0000ABCDEF123456".parse::<ServerId>().unwrap();
    assert_eq!(id.to_string(), "0000abcdef123456");
    for invalid in [
        "",
        "123",
        "00000000000000000",
        "000000000000000g",
        "../0000000000000",
    ] {
        assert!(invalid.parse::<ServerId>().is_err(), "accepted {invalid:?}");
    }
}

#[test]
fn fragmented_messages_are_emitted_in_order_after_their_delimiters() {
    let mut decoder = framing::Decoder::default();
    decoder.push(b"{\"value\":", 1024).unwrap();
    assert!(decoder.decode_next::<Value>().unwrap().is_none());
    decoder.push(b"1}", 1024).unwrap();
    assert!(decoder.decode_next::<Value>().unwrap().is_none());
    decoder.push(b"\n{\"value\":2}\n{", 1024).unwrap();
    assert_eq!(
        decoder.decode_next::<Value>().unwrap(),
        Some(json!({"value": 1}))
    );
    assert_eq!(
        decoder.decode_next::<Value>().unwrap(),
        Some(json!({"value": 2}))
    );
    assert!(decoder.decode_next::<Value>().unwrap().is_none());
    decoder.push(b"\"value\":3}\n", 1024).unwrap();
    assert_eq!(
        decoder.decode_next::<Value>().unwrap(),
        Some(json!({"value": 3}))
    );
}

#[test]
fn message_limits_include_the_delimiter() {
    let mut reader = Cursor::new(b"null\ntrue\n");
    assert_eq!(framing::read(&mut reader, 5).unwrap().unwrap(), b"null\n");
    assert_eq!(framing::read(&mut reader, 5).unwrap().unwrap(), b"true\n");
    assert!(framing::read(&mut reader, 5).unwrap().is_none());
    let error = framing::read(&mut Cursor::new(b"null\n"), 4).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn messages_are_encoded_as_json_followed_by_one_delimiter() {
    assert_eq!(
        framing::encode(&json!({"value": "a\nb"})).unwrap(),
        b"{\"value\":\"a\\nb\"}\n"
    );
}

#[test]
fn failed_binding_preserves_the_existing_listener() {
    let fixture = SocketFixture::new();
    let listener = Listener::bind(&fixture.socket).unwrap();
    assert!(Listener::bind(&fixture.socket).is_err());
    assert!(Stream::connect(&fixture.socket).is_ok());
    assert!(listener.accept().is_ok());
    drop(listener);
    assert!(!fixture.socket.as_path().exists());
}

#[test]
fn binding_does_not_replace_a_regular_file() {
    let fixture = SocketFixture::new();
    fs::write(fixture.socket.as_path(), b"keep me").unwrap();
    assert!(Listener::bind(&fixture.socket).is_err());
    let mut contents = String::new();
    fs::File::open(fixture.socket.as_path())
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "keep me");
}

#[cfg(unix)]
#[test]
fn managed_sockets_remain_connectable_with_long_runtime_paths() {
    use std::{
        os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::SocketAddr},
        process::Command,
        time::Duration,
    };

    const CHILD_RUNTIME: &str = "ZESS_IPC_LONG_RUNTIME_CHILD";
    let Some(runtime) = std::env::var_os(CHILD_RUNTIME).map(PathBuf::from) else {
        let fixture = tempfile::tempdir_in("/tmp").unwrap();
        for length in [70, 110] {
            let runtime = fixture
                .path()
                .join("x".repeat(length - fixture.path().as_os_str().as_bytes().len() - 1));
            fs::create_dir(&runtime).unwrap();

            let result = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "managed_sockets_remain_connectable_with_long_runtime_paths",
                    "--nocapture",
                ])
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("TMPDIR", &runtime)
                .env(CHILD_RUNTIME, &runtime)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "runtime path length {length}: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return;
    };

    let id = "fedcba9876543210";
    let preferred_session = runtime.join(format!("zess/run/{id}.sock"));
    let session_fits = SocketAddr::from_pathname(&preferred_session).is_ok();
    assert_eq!(session_fits, runtime.as_os_str().as_bytes().len() == 70);

    // Named sessions prepare their socket directory before any workspace session exists.
    let session = SocketPath::by_id(id.parse().unwrap()).unwrap();
    assert_eq!(session.as_path() == preferred_session, session_fits);

    let parent = session.as_path().parent().unwrap();
    assert_eq!(
        fs::metadata(parent).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let listener = Listener::bind(&session).unwrap();
    let mut client = Stream::connect(&session).unwrap();
    std::io::Write::write_all(&mut client, b"ready").unwrap();
    let mut connected = listener.accept().unwrap();
    connected
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut message = [0; 5];
    connected.read_exact(&mut message).unwrap();
    assert_eq!(&message, b"ready");
    assert!(SocketPath::discover().unwrap().contains(&session));
    drop(listener);
    assert!(!session.as_path().exists());
    assert!(SocketPath::discover().unwrap().is_empty());
    let workspace = SocketPath::for_workspace(&runtime).unwrap();
    assert_eq!(workspace.as_path().parent(), session.as_path().parent());

    if !session_fits {
        let session_directory = session.as_path().parent().unwrap();
        fs::remove_dir(session_directory).unwrap();
        std::os::unix::fs::symlink(&runtime, session_directory).unwrap();
        assert!(SocketPath::by_id(id.parse().unwrap()).is_err());
        assert!(SocketPath::discover().is_err());
        fs::remove_file(session_directory).unwrap();
        fs::remove_dir(session_directory.parent().unwrap()).unwrap();
    }
}
