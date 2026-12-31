use super::*;

struct Device {
    phase: Arc<Phase>,
    value: Arc<Mutex<String>>,
    calls: Arc<Mutex<Vec<String>>>,
    fail_write: bool,
}

struct ReadJob {
    phase: Arc<Phase>,
    ready_at: usize,
    text: Option<String>,
}
impl ClipboardReadJob for ReadJob {
    fn poll(&mut self) -> Option<Result<String>> {
        if self.phase.load(Ordering::SeqCst) >= self.ready_at {
            self.text.take().map(Ok)
        } else {
            None
        }
    }
}

struct WriteJob {
    phase: Arc<Phase>,
    ready_at: usize,
    value: Arc<Mutex<String>>,
    text: String,
    fail: bool,
}
impl ClipboardWriteJob for WriteJob {
    fn poll(&mut self) -> Option<Result<()>> {
        if self.phase.load(Ordering::SeqCst) >= self.ready_at {
            if self.fail {
                Some(Err(anyhow::anyhow!("native clipboard write failed")))
            } else {
                *self.value.lock().unwrap() = self.text.clone();
                Some(Ok(()))
            }
        } else {
            None
        }
    }
}
impl Clipboard for Device {
    type ReadJob = ReadJob;
    type WriteJob = WriteJob;
    fn read(&mut self, _: bool) -> Result<ReadJob> {
        let text = self.value.lock().unwrap().clone();
        self.calls.lock().unwrap().push(format!("read:{text}"));
        Ok(ReadJob {
            phase: self.phase.clone(),
            ready_at: self.phase.load(Ordering::SeqCst),
            text: Some(text),
        })
    }
    fn write(&mut self, _: bool, text: String, _: &mut impl Write) -> Result<Option<WriteJob>> {
        self.calls.lock().unwrap().push(format!("write:{text}"));
        Ok(Some(WriteJob {
            phase: self.phase.clone(),
            ready_at: self.phase.load(Ordering::SeqCst) + 2,
            value: self.value.clone(),
            text,
            fail: self.fail_write,
        }))
    }
}

fn device(phase: Arc<Phase>) -> Device {
    Device {
        phase,
        value: Arc::new(Mutex::new("old".into())),
        calls: Arc::default(),
        fail_write: false,
    }
}

#[test]
fn a_late_symbol_name_cannot_overwrite_a_new_word_copy() {
    let mut registry = Registry::<()>::default();
    for (key, command) in [("s", "copy-symbol-name"), ("w", "copy-word")] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("text", "normal", &[key], command);
    }
    let mut state = view_state(
        BufferKind::Text {
            path: Some("main.cc".into()),
        },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.buffers[0].language.symbol_name = true;
    let ServerMessage::Document(DocumentEvent::Snapshot(mut document)) = document_contents() else {
        unreachable!()
    };
    document.path = Some("main.cc".into());
    document.text = "save".into();
    let phase = Arc::new(Phase::default());
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot_with_bindings(1, state, registry.binding_catalog()),
                    ServerMessage::Document(DocumentEvent::Snapshot(document)),
                ],
            ),
            (
                4,
                vec![ServerMessage::SymbolName {
                    id: 1,
                    name: Some("api::User::save".into()),
                }],
            ),
            (8, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut provider = device(phase.clone());
    let mut terminal = ScriptedTerminal {
        phase,
        events: [
            key(KeyCode::Char('s')),
            None,
            key(KeyCode::Char('w')),
            None,
            None,
            None,
            None,
            None,
            None,
        ]
        .into(),
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut provider,
    )
    .unwrap();
    let requests = messages(&output)
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::CopySymbolName { id, position } => Some((id, position)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        [(
            1,
            zess_protocol::SymbolPosition {
                buffer_id: 7,
                version: 1,
                row: 0,
                column: 0
            },
        )]
    );
    assert_eq!(*provider.calls.lock().unwrap(), ["write:save"]);
}

#[test]
fn clipboard_replies_follow_received_writes_and_reads_in_order() {
    let phase = Arc::new(Phase::default());
    let stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (
                0,
                vec![
                    attached(),
                    snapshot(1, SessionSnapshot::default()),
                    ServerMessage::ClipboardWrite {
                        text: "first".into(),
                    },
                    ServerMessage::ClipboardRead {
                        id: 7,
                        primary: false,
                    },
                    ServerMessage::ClipboardWrite {
                        text: "second".into(),
                    },
                ],
            ),
            (6, vec![ServerMessage::Exited]),
        ],
        None,
    );
    let output = stream.output.clone();
    let mut provider = device(phase.clone());
    let mut terminal = ScriptedTerminal {
        phase,
        events: std::iter::repeat_n(None, 12).collect(),
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut provider,
    )
    .unwrap();
    assert_eq!(
        *provider.calls.lock().unwrap(),
        ["write:first", "read:first", "write:second"]
    );
    assert_eq!(*provider.value.lock().unwrap(), "second");
    assert!(messages(&output).iter().any(|message| matches!(message, ClientMessage::ClipboardResponse { id: 7, text: Some(text), error: None } if text == "first")));
}

#[cfg(windows)]
#[test]
fn local_editor_and_server_share_the_windows_primary_selection() {
    let mut registry = Registry::<()>::default();
    for (key, command) in [
        ("\"", "select-register"),
        ("p", "paste-after"),
        ("y", "yank"),
    ] {
        registry.register_action(
            command,
            "",
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("text", "normal", &[key], command);
    }
    let mut state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    state.views[0].selection = ViewSelection::Text {
        ranges: vec![zess_protocol::TextRange { anchor: 0, head: 1 }],
        primary: 0,
    };
    let document = DocumentSnapshot {
        buffer_id: 7,
        version: 1,
        modified: false,
        readonly: false,
        language: None,
        path: None,
        history: Default::default(),
        text: "原".into(),
    };

    let phase = Arc::new(Phase::default());
    let mut stream = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state, registry.binding_catalog()),
                ServerMessage::Document(DocumentEvent::Snapshot(document)),
            ],
        )],
        None,
    );
    stream.reply = Box::new(|message| match message {
        ClientMessage::Resize { width: 81, .. } => Some(ServerMessage::ClipboardRead {
            id: 7,
            primary: true,
        }),
        ClientMessage::ClipboardResponse { id: 7, text, error } => {
            assert_eq!(error, None);
            assert_eq!(text.as_deref(), Some("原"));
            Some(ServerMessage::ClipboardWritePrimary {
                text: "remote\n".into(),
            })
        }
        ClientMessage::Document(DocumentRequest::Edit {
            buffer_id: 7,
            changes,
            ..
        }) => {
            let [change] = changes.as_slice() else {
                panic!("paste did not produce one change");
            };
            assert_eq!(change.insert, "remote\n");
            Some(ServerMessage::Exited)
        }
        _ => None,
    });
    let mut terminal = ScriptedTerminal {
        phase,
        events: [
            key(KeyCode::Char('"')),
            key(KeyCode::Char('*')),
            key(KeyCode::Char('y')),
            Some(Event::Resize(81, 24)),
            None,
            None,
            key(KeyCode::Char('"')),
            key(KeyCode::Char('*')),
            key(KeyCode::Char('p')),
            None,
            None,
        ]
        .into(),
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_connection_with_devices(
        ScriptedFactory(VecDeque::from([stream])),
        &[],
        &mut terminal,
        &mut TerminalClipboard::default(),
    )
    .unwrap();
}
