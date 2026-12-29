use super::*;
use crate::{
    client_connection::AttachRequest,
    client_detach::{ClientDetach, LeaveTarget, PendingRestart},
    editor::ClientEditor,
};
use std::ops::ControlFlow;
use zess_plugin::{IdentityRegistry, RestartTarget};
use zess_protocol::RestartPlan;

struct RestartFactory(ScriptedFactory);

impl ConnectionFactory for RestartFactory {
    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError> {
        self.0.connect(context)
    }

    fn prepare_restart(&self, session: &SessionId, client: &str) -> Result<RestartLauncher> {
        assert_eq!(session.0, "session");
        assert_eq!(client, "resumed");
        Ok(Box::new(|_| {
            panic!("launch must wait for terminal restoration")
        }))
    }
}

fn restart_bindings() -> zess_plugin::BindingCatalog {
    let mut registry = session_menu_registry();
    for (name, description) in RestartTarget::action_infos() {
        registry.register_command(
            name,
            description,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    registry.binding_catalog()
}

fn restart_snapshot() -> ServerMessage {
    let state = view_state(
        BufferKind::Data {
            name: "review".into(),
        },
        ViewContent::Items { rows: Vec::new() },
        &["global", "data", "review"],
    );
    snapshot_with_bindings(1, state, restart_bindings())
}

fn command(name: &str) -> [Option<Event>; 3] {
    [
        key(KeyCode::Char(':')),
        Some(Event::Paste(name.into())),
        key(KeyCode::Enter),
    ]
}

fn interact<const N: usize>(
    streams: [ScriptedStream; N],
    events: VecDeque<Option<Event>>,
) -> Option<Restart> {
    let mut terminal = ScriptedTerminal {
        phase: streams[0].phase.clone(),
        events,
        wait_at: None,
        output: Vec::new(),
        mouse: false,
    };
    run_sessions(
        ClientConnection::disconnected(Box::new(RestartFactory(ScriptedFactory(VecDeque::from(
            streams,
        ))))),
        &[],
        &mut terminal,
        &mut UnusedClipboard,
        &IdentityPlatform,
        Some(&ScriptedSessionMenu::default()),
        Some(ResumeClient {
            session: SessionId("session".into()),
            client_id: "resumed".into(),
        }),
    )
    .unwrap()
}

#[test]
fn session_restart_waits_for_confirmation_workspace_save_and_server_exit() {
    let phase = Arc::new(Phase::default());
    let mut stream = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, vec![attached(), restart_snapshot()]),
            (6, vec![ServerMessage::WorkspaceViewSaved]),
        ],
        None,
    );
    let waited = stream.waited.clone();
    stream.workspace_view_reply = Box::new(|| None);
    stream.reply = Box::new(move |message| {
        if let ClientMessage::Restart {
            target,
            expected_session,
            expected_instance,
        } = message
        {
            assert_eq!(target, RestartTarget::Session);
            assert_eq!(expected_session.0, "session");
            assert_eq!(expected_instance.0, "server");
            assert!(phase.load(Ordering::SeqCst) >= 6);
            return Some(ServerMessage::RestartReady {
                plan: RestartPlan::Session {
                    workspace: "/project".into(),
                    name: None,
                    config: None,
                },
            });
        }
        None
    });
    let mut events = VecDeque::from(command("restart-session"));
    events.extend([None, key(KeyCode::Enter), None, None, None]);
    let restart = interact([stream], events).unwrap();
    assert!(
        matches!(restart, Restart::Session { plan: RestartPlan::Session { workspace, .. }, .. } if workspace == std::path::Path::new("/project"))
    );
    assert_eq!(waited.load(Ordering::SeqCst), 1);
}

#[test]
fn cancelled_and_denied_session_restarts_leave_the_client_available_for_commands() {
    let mut stream = ScriptedStream::new(
        Arc::default(),
        vec![(0, vec![attached(), restart_snapshot()])],
        None,
    );
    let waited = stream.waited.clone();
    let output = stream.output.clone();
    stream.reply = Box::new(|message| match message {
        ClientMessage::Restart {
            target: RestartTarget::Session,
            ..
        } => Some(ServerMessage::RestartDenied {
            reason: "busy".into(),
        }),
        ClientMessage::Restart {
            target: RestartTarget::Client,
            ..
        } => Some(ServerMessage::RestartReady {
            plan: RestartPlan::Client,
        }),
        _ => None,
    });
    let mut events = VecDeque::new();
    for answer in [KeyCode::Char('n'), KeyCode::Esc, KeyCode::Enter] {
        events.extend(command("restart-session"));
        events.extend([None, key(answer), None, None]);
    }
    events.extend(command("restart-session extra"));
    events.extend([None, key(KeyCode::Enter), None, None]);
    events.extend(command("restart-client"));
    events.extend([None, None]);
    assert!(matches!(
        interact([stream], events).unwrap(),
        Restart::Client { .. }
    ));
    assert_eq!(waited.load(Ordering::SeqCst), 0);
    let targets = messages(&output)
        .into_iter()
        .filter_map(|message| match message {
            ClientMessage::Restart { target, .. } => Some(target),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(targets, [RestartTarget::Session, RestartTarget::Client]);
}

#[test]
fn queued_enter_repeat_modified_enter_and_y_cannot_restart_the_session() {
    let mut stream = ScriptedStream::new(
        Arc::default(),
        vec![(0, vec![attached(), restart_snapshot()])],
        None,
    );
    let output = stream.output.clone();
    stream.reply = Box::new(|message| match message {
        ClientMessage::Restart { target, .. } => {
            assert_eq!(target, RestartTarget::Client);
            Some(ServerMessage::RestartReady {
                plan: RestartPlan::Client,
            })
        }
        _ => None,
    });
    let mut events = VecDeque::from(command("restart-session"));
    events.extend([
        Some(Event::Resize(54, 16)),
        key(KeyCode::Enter),
        None,
        Some(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))),
        Some(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        ))),
        key(KeyCode::Char('y')),
        key(KeyCode::Esc),
    ]);
    events.extend(command("restart-client"));
    events.extend([None, None]);
    assert!(matches!(
        interact([stream], events),
        Some(Restart::Client { .. })
    ));
    assert!(messages(&output).iter().any(|message| matches!(
        message,
        ClientMessage::Resize {
            width: 54,
            height: 16
        }
    )));
}

#[test]
fn a_detach_after_restart_submission_does_not_launch_a_replacement() {
    let mut stream = ScriptedStream::new(
        Arc::default(),
        vec![(0, vec![attached(), restart_snapshot()])],
        None,
    );
    stream.reply = Box::new(|message| {
        matches!(message, ClientMessage::Restart { .. }).then_some(ServerMessage::Detached {
            disposition: zess_protocol::ClientExitDisposition::Retained,
        })
    });
    let mut events = VecDeque::from(command("restart-client"));
    events.extend([None, None]);
    assert!(interact([stream], events).is_none());
}

fn requested_restart(target: RestartTarget) -> ClientDetach {
    let remote = RemoteStateCache {
        session_id: SessionId("session".into()),
        server_instance: ServerInstanceId("server".into()),
        revision: 1,
        state: SessionSnapshot::default(),
    };
    let factory = RestartFactory(ScriptedFactory(VecDeque::new()));
    let restart = PendingRestart::prepare(
        target,
        &ClientConnection::disconnected(Box::new(factory)),
        &remote,
        Some("resumed"),
    )
    .unwrap();
    let mut detach = ClientDetach::Idle;
    let workbench = workbench::Workbench::default();
    detach
        .request(&workbench, &remote.state, LeaveTarget::Restart(restart))
        .unwrap();
    detach
}

#[test]
fn replay_cancels_a_pending_session_restart_and_returns_the_key_to_the_editor() {
    let mut detach = requested_restart(RestartTarget::Session);
    let enter = ReceivedInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut editor = ClientEditor::default();
    editor.set_catalog(restart_bindings(), IdentityRegistry::default());
    assert!(!detach.handle_restart_input(&enter, true, &editor));
    assert!(!detach.requested());
}

#[test]
fn changing_the_restart_confirmation_key_keeps_escape_available_during_sync() {
    let mut detach = requested_restart(RestartTarget::Session);
    let mut registry = session_menu_registry();
    registry
        .keymap
        .map("confirmation", "prompt", vec!["Enter".into()], None);
    registry.binding("confirmation", "prompt", &["y"], "prompt.submit");
    let mut editor = ClientEditor::default();
    editor.set_catalog(registry.binding_catalog(), IdentityRegistry::default());
    let mut frame = Frame {
        width: 120,
        height: 24,
        ..Frame::default()
    };
    let notice = detach.render_restart_notice(&mut frame, &editor).unwrap();
    assert_eq!(
        notice.message,
        "Restart this session?  [y] Confirm  [n]/[Esc] Cancel  Resets open documents, layout and undo history."
    );

    let press = |code| ReceivedInput::Key(KeyEvent::new(code, KeyModifiers::NONE));
    assert!(detach.handle_restart_input(&press(KeyCode::Enter), false, &editor));
    assert!(!detach.leaving());
    assert!(detach.handle_restart_input(&press(KeyCode::Char('y')), false, &editor));
    assert!(detach.leaving());
    assert!(detach.handle_restart_input(&press(KeyCode::Esc), false, &editor));
    assert!(!detach.requested());
}

#[test]
fn session_restart_shows_the_reset_warning_and_both_choices_on_narrow_and_wide_terminals() {
    let detach = requested_restart(RestartTarget::Session);
    let mut editor = ClientEditor::default();
    editor.set_catalog(restart_bindings(), IdentityRegistry::default());
    for (width, height) in [(54, 16), (100, 24), (120, 24)] {
        let mut frame = Frame {
            width,
            height,
            rows: vec![FrameRow::default(); usize::from(height - 1)],
            ..Default::default()
        };
        let notice = detach.render_restart_notice(&mut frame, &editor);
        if width < 120 {
            assert_eq!(
                frame.rows[frame.rows.len() - 2].spans[0].text,
                "Restart this session?"
            );
            assert!(
                notice
                    .as_ref()
                    .unwrap()
                    .message
                    .starts_with("[Enter] Confirm")
            );
        }
        let mut output = Vec::new();
        render(
            &mut output,
            &frame,
            width,
            height,
            notice.as_ref(),
            &mut None,
        )
        .unwrap();
        let visible = String::from_utf8(output)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for text in [
            "Restart this session?",
            "Resets open documents, layout and undo history.",
            "[Enter] Confirm",
            "[n]/[Esc] Cancel",
        ] {
            assert!(visible.contains(text), "{width}x{height}: {visible:?}");
        }
    }
}

fn sent_restart() -> ClientDetach {
    let mut detach = requested_restart(RestartTarget::Client);
    send_restart(&mut detach, &SessionId("session".into()));
    detach
}

fn send_restart(detach: &mut ClientDetach, session: &SessionId) {
    let state = SessionSnapshot::default();
    let workbench = workbench::Workbench::default();
    let stream = ScriptedStream::new(Arc::default(), Vec::new(), None);
    let mut connection = Connection::connect(
        Box::new(stream),
        Arc::default(),
        "resumed",
        &[],
        Some(session),
        80,
        24,
    )
    .unwrap();
    connection.poll().unwrap();
    let view = workbench.workspace_view(&state);
    detach
        .send_if_ready(&mut connection, &workbench, &state, Some(&view))
        .unwrap();
    assert!(detach.sent_on_connection());
}

#[test]
fn an_unconfirmed_restart_keeps_its_deadline_across_reattachment() {
    let mut detach = sent_restart();
    let now = Instant::now();
    detach.check_restart_timeout(now).unwrap();
    let expired = now + EXIT_NOTICE_TIMEOUT;
    assert!(detach.check_restart_timeout(expired).is_err());
    detach.reattached();
    detach.reattached();
    assert!(detach.blocks_input());
    assert!(detach.check_restart_timeout(expired).is_err());
    send_restart(&mut detach, &SessionId("session".into()));
    assert!(detach.check_restart_timeout(expired).is_err());
}

#[test]
fn cancelling_authentication_after_a_lost_restart_reply_keeps_in_process_retry_available() {
    for timed_out in [false, true] {
        let mut detach = sent_restart();
        let mut page = ConnectionPage::new("test".into());
        let mut ui = ClientUiState {
            notice: None,
            session_errors_dismissed: false,
            dirty: false,
        };
        let wake = Arc::new(WakeSignal::default());
        let session = SessionId("session".into());
        let request = AttachRequest {
            client_id: "resumed",
            files: &[],
            session: Some(&session),
            size: (80, 24),
        };
        let mut connection = ClientConnection::disconnected(Box::new(AuthFactory {
            preparations: AtomicUsize::new(0),
        }));
        if timed_out {
            let expired = Instant::now() + EXIT_NOTICE_TIMEOUT;
            let failed = connection
                .expire(expired, &mut ui, &mut page, &mut detach)
                .unwrap();
            assert!(matches!(failed, ClientConnection::Failed { .. }));
            assert!(!detach.requested());
            let ControlFlow::Continue(retry) = failed.retry(&mut page, None, request.client_id)
            else {
                panic!("an unknown restart outcome must not launch a replacement")
            };
            connection = retry;
        }

        loop {
            connection = connection
                .advance(&mut page, &mut ui, &wake, &request)
                .unwrap()
                .unwrap();
            if page.awaiting_input() {
                connection = connection
                    .cancel(&mut page, false, &mut detach)
                    .unwrap()
                    .unwrap();
            }
            if matches!(connection, ClientConnection::Failed { .. }) {
                break;
            }
            assert!(wake.wait(ATTACH_TIMEOUT));
        }
        assert!(detach.recovering());
        let ControlFlow::Continue(retry) = connection.retry(&mut page, None, request.client_id)
        else {
            panic!("retry must reconnect the original client")
        };
        assert!(matches!(retry, ClientConnection::Disconnected { .. }));
        detach.reattached();
        assert!(!detach.requested());
        assert!(!detach.blocks_input());
        assert!(
            retry
                .cancel(&mut page, false, &mut detach)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn restarting_client_rejects_edits_during_resync_and_accepts_them_after_denial() {
    let phase = Arc::new(Phase::default());
    let state = view_state(
        BufferKind::Text { path: None },
        ViewContent::Text { lines: Vec::new() },
        &["global", "text"],
    );
    let first = ScriptedStream::new(
        phase.clone(),
        vec![(
            0,
            vec![
                attached(),
                snapshot_with_bindings(1, state, restart_bindings()),
                document_contents(),
            ],
        )],
        Some(5),
    );
    let first_output = first.output.clone();
    let mut second = ScriptedStream::new(
        phase,
        vec![
            (
                0,
                vec![attached(), document_snapshot(2), document_contents()],
            ),
            (8, vec![ServerMessage::WorkspaceViewSaved]),
        ],
        None,
    );
    let second_output = second.output.clone();
    second.workspace_view_reply = Box::new(|| None);
    second.reply = Box::new(|message| match message {
        ClientMessage::Restart { .. } => Some(ServerMessage::RestartDenied {
            reason: "busy".into(),
        }),
        ClientMessage::Document(DocumentRequest::Edit { .. }) => Some(ServerMessage::Exited),
        _ => None,
    });
    let mut events = VecDeque::from(command("restart-client"));
    events.extend([
        None,
        None,
        Some(Event::Paste("blocked".into())),
        None,
        None,
        None,
        Some(Event::Paste("accepted".into())),
        None,
        None,
    ]);
    assert!(interact([first, second], events).is_none());
    assert!(
        messages(&first_output)
            .iter()
            .any(|message| matches!(message, ClientMessage::Restart { .. }))
    );
    let sent = messages(&second_output);
    let actions = sent
        .iter()
        .filter(|message| {
            matches!(
                message,
                ClientMessage::SaveWorkspaceView { .. }
                    | ClientMessage::Restart { .. }
                    | ClientMessage::Document(DocumentRequest::Edit { .. })
            )
        })
        .collect::<Vec<_>>();
    assert!(matches!(actions.as_slice(), [
        ClientMessage::SaveWorkspaceView { .. },
        ClientMessage::Restart { target: RestartTarget::Client, .. },
        ClientMessage::Document(DocumentRequest::Edit { changes, .. }),
    ] if changes == &[DocumentChange { start: 0, end: 0, insert: "accepted".into() }]));
}

struct AuthFactory {
    preparations: AtomicUsize,
}

impl ConnectionFactory for AuthFactory {
    fn connect(
        &mut self,
        context: &ConnectionContext,
    ) -> Result<Box<dyn ConnectionStream>, ConnectionError> {
        assert_eq!(context.session_id(), Some(&SessionId("session".into())));
        context
            .authenticate(AuthenticationPrompt {
                message: "SSH password".into(),
                kind: AuthenticationKind::Secret,
            })
            .map_err(ConnectionError::non_retryable)?;
        panic!("authentication should have been cancelled")
    }

    fn prepare_restart(&self, session: &SessionId, client_id: &str) -> Result<RestartLauncher> {
        assert_eq!(session.0, "session");
        assert_eq!(client_id, "resumed");
        let attempt = self.preparations.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            anyhow::bail!("installation incomplete");
        }
        Ok(Box::new(move |plan| {
            assert!(matches!(plan, RestartPlan::Client));
            if attempt == 1 {
                anyhow::bail!("invalid executable");
            }
            Ok(())
        }))
    }
}

struct RecoveryTerminal {
    output: Vec<u8>,
    wake: Arc<WakeSignal>,
    deadline: Instant,
    keys: VecDeque<(&'static str, KeyCode)>,
}

impl TerminalIo for RecoveryTerminal {
    type Writer = Vec<u8>;
    fn writer(&mut self) -> &mut Self::Writer {
        &mut self.output
    }
    fn size(&self) -> Result<(u16, u16)> {
        Ok((80, 24))
    }
    fn mouse_capture(&self) -> bool {
        false
    }
    fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
        assert!(!enabled);
        Ok(())
    }
    fn wake_signal(&self) -> Arc<WakeSignal> {
        self.wake.clone()
    }
    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Event>> {
        assert!(Instant::now() < self.deadline);
        let &(prompt, code) = self
            .keys
            .front()
            .expect("the last retry should leave the terminal");
        if String::from_utf8_lossy(&self.output).contains(prompt) {
            self.keys.pop_front();
            return Ok(key(code));
        }
        self.wake.wait(timeout);
        Ok(None)
    }
}

#[test]
fn cancelled_recovery_keeps_the_original_client_for_retries_after_launch_failures() {
    let mut terminal = RecoveryTerminal {
        output: Vec::new(),
        wake: Arc::default(),
        deadline: Instant::now() + ATTACH_TIMEOUT,
        keys: VecDeque::from([
            ("SSH password", KeyCode::Esc),
            ("[r] retry", KeyCode::Char('r')),
            ("[r] retry", KeyCode::Char('r')),
        ]),
    };
    let first = ClientConnection::disconnected(Box::new(AuthFactory {
        preparations: AtomicUsize::new(0),
    }));
    let resume = ResumeClient {
        session: SessionId("session".into()),
        client_id: "resumed".into(),
    };
    let retry = |connection, identity, terminal: &mut RecoveryTerminal| {
        run_sessions(
            connection,
            &[],
            terminal,
            &mut UnusedClipboard,
            &IdentityPlatform,
            Some(&ScriptedSessionMenu::default()),
            Some(identity),
        )
        .unwrap()
        .unwrap()
    };
    let restart = retry(first, resume, &mut terminal);
    assert!(terminal.keys.is_empty());
    let (failed, resume) = restart.launch().unwrap().unwrap();
    assert!(matches!(failed, ClientConnection::Failed { .. }));
    terminal.output.clear();
    terminal.keys.push_back(("[r] retry", KeyCode::Char('r')));
    let replacement = retry(failed, resume, &mut terminal);
    assert!(replacement.launch().unwrap().is_none());
    assert!(terminal.keys.is_empty());
}

#[test]
fn retry_after_recovery_reconnects_in_the_same_process() {
    let phase = Arc::new(Phase::default());
    let first = ScriptedStream::new(
        phase.clone(),
        vec![
            (0, vec![attached(), restart_snapshot()]),
            (
                1,
                vec![ServerMessage::Rejected {
                    reason: "disconnected".into(),
                }],
            ),
        ],
        None,
    );
    let mut second =
        ScriptedStream::new(phase, vec![(0, vec![attached(), restart_snapshot()])], None);
    second.reply = Box::new(|message| {
        matches!(message, ClientMessage::Resize { .. }).then_some(ServerMessage::Exited)
    });
    let output = second.output.clone();
    let events = VecDeque::from([None, key(KeyCode::Char('r')), None, None, None, None]);
    assert!(interact([first, second], events).is_none());
    assert!(messages(&output).iter().any(|message| matches!(message,
        ClientMessage::Attach { expected_session: Some(session), client_id, files, .. }
        if session.0 == "session" && client_id == "resumed" && files.is_empty()
    )));
}
