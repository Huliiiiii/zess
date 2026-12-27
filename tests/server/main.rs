#![cfg(unix)]

mod framing;
mod git_commit;
mod reconnect;
mod restart;
mod sessions;
mod terminal_input;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

struct Server {
    root: PathBuf,
    workspace: PathBuf,
    socket: PathBuf,
    child: Child,
}

impl Server {
    fn new() -> Self {
        Self::with_socket(|_| Some(PathBuf::from("zess/run/0123456789abcdef.sock")))
    }

    fn with_socket(socket: impl FnOnce(&Path) -> Option<PathBuf>) -> Self {
        Self::start(Path::new(env!("CARGO_BIN_EXE_zess")), socket)
    }

    fn start(executable: &Path, socket: impl FnOnce(&Path) -> Option<PathBuf>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "zess-restart-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let socket = socket(&workspace);
        if let Some(socket) = &socket {
            fs::create_dir_all(root.join(socket).parent().unwrap()).unwrap();
        }
        fs::write(workspace.join("saved.txt"), "saved\n").unwrap();
        let mut command = Command::new(executable);
        command.args(["server", "--workspace"]).arg(&workspace);
        if let Some(socket) = &socket {
            command.arg("--socket").arg(socket);
        }
        let child = command
            .args(["--", "saved.txt"])
            .current_dir(&root)
            .env("XDG_RUNTIME_DIR", &root)
            .env("XDG_CONFIG_HOME", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self {
            socket: root.join(
                socket
                    .as_deref()
                    .unwrap_or_else(|| Path::new("pending.sock")),
            ),
            root,
            workspace,
            child,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let socket = loop {
            let socket = socket.as_ref().map_or_else(
                || {
                    fs::read_dir(server.root.join("zess/run"))
                        .ok()
                        .and_then(|entries| {
                            entries
                                .filter_map(Result::ok)
                                .map(|entry| entry.path())
                                .find(|path| {
                                    path.extension()
                                        .is_some_and(|extension| extension == "sock")
                                })
                        })
                },
                |socket| Some(server.root.join(socket)),
            );
            if let Some(socket) = socket
                && UnixStream::connect(&socket).is_ok()
            {
                break socket;
            }
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "server exited before listening"
            );
            assert!(Instant::now() < deadline, "server startup timed out");
            thread::sleep(Duration::from_millis(10));
        };
        server.socket = socket;
        server
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zess"));
        command
            .current_dir(&self.root)
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("XDG_CONFIG_HOME", &self.root);
        command
    }

    fn command(&self, arguments: &[&str]) -> Output {
        self.cli().args(arguments).output().unwrap()
    }

    fn status(&self) -> Value {
        let mut stream = connect(&self.socket);
        send(&mut stream, &json!({"type": "status"}));
        receive(&mut BufReader::new(stream))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.command(&[
            "session",
            "stop",
            "--socket",
            self.socket.to_str().unwrap(),
            "--force",
        ]);
        // This handle always belongs to the child created by this fixture.
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn connect(socket: &Path) -> UnixStream {
    static VERSION: LazyLock<String> = LazyLock::new(|| {
        zess_build::BUILD_VERSION.map_or_else(
            || zess_build::development_version(Path::new(env!("CARGO_BIN_EXE_zess"))).unwrap(),
            str::to_owned,
        )
    });
    let mut stream = UnixStream::connect(socket).unwrap();
    send(
        &mut stream,
        &json!({
            "type": "hello",
            "protocol_version": zess_protocol::PROTOCOL_VERSION,
            "build_id": VERSION.as_str(),
        }),
    );
    let hello = receive(&mut BufReader::new(stream.try_clone().unwrap()));
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["protocol_version"], zess_protocol::PROTOCOL_VERSION);
    assert_eq!(hello["build_id"], VERSION.as_str());
    stream
}

fn send(stream: &mut UnixStream, message: &Value) {
    writeln!(stream, "{message}").unwrap();
}

fn receive(reader: &mut BufReader<UnixStream>) -> Value {
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn receive_type(reader: &mut BufReader<UnixStream>, kind: &str) -> Value {
    loop {
        let message = receive(reader);
        assert_ne!(message["type"], "rejected", "{message}");
        if message["type"] == kind {
            return message;
        }
    }
}

fn attach(server: &Server, client_id: &str) -> (BufReader<UnixStream>, Value) {
    let mut stream = connect(&server.socket);
    send(
        &mut stream,
        &json!({"type": "attach", "client_id": client_id, "width": 80, "height": 24}),
    );
    let mut reader = BufReader::new(stream);
    let attached = receive_type(&mut reader, "attached");
    (reader, attached)
}

fn focused_document(reader: &mut BufReader<UnixStream>) -> Value {
    let snapshot = receive_type(reader, "snapshot");
    let state = &snapshot["state"];
    let view = state["views"]
        .as_array()
        .unwrap()
        .iter()
        .find(|view| view["view_id"] == state["focused_view"])
        .unwrap();
    send(
        reader.get_mut(),
        &json!({"type":"document","kind":"read","buffer_id":view["buffer_id"]}),
    );
    let document = receive_type(reader, "document");
    assert_eq!(document["kind"], "snapshot");
    document
}

fn insert_at_start(document: &Value, text: &str) -> Value {
    json!({"type":"document", "kind":"edit", "buffer_id":document["buffer_id"], "sequence":1,
        "base_version":document["version"], "changes":[{"start":0,"end":0,"insert":text}]})
}

fn document_receipt(reader: &mut BufReader<UnixStream>, request: &Value, expected: &str) -> Value {
    send(reader.get_mut(), request);
    let reply = receive_type(reader, "document");
    assert_eq!(reply["kind"], expected, "{reply}");
    assert_eq!(reply["sequence"], request["sequence"]);
    reply
}

fn save_document(reader: &mut BufReader<UnixStream>, edit: &Value) {
    document_receipt(
        reader,
        &json!({"type":"document", "kind":"save", "buffer_id":edit["buffer_id"],
        "sequence":2, "version":edit["version"]}),
        "saved",
    );
}
