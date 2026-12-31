use super::*;
use zess_protocol::{
    TextRange,
    workspace_view::{DocumentViewState, WorkspaceDraft},
};

pub(super) fn restore_session(spec: RestartSpec<'_>) -> Result<SessionId> {
    assert_eq!(spec.protocol_version, zess_protocol::PROTOCOL_VERSION);
    assert_eq!(spec.name, Some("work"));
    assert_eq!(
        spec.config.unwrap().canonicalize()?,
        spec.workspace.join("init.w")
    );
    let mut replacement = Session::new(
        spec.workspace.to_owned(),
        &[],
        spec.config.map(Path::to_owned),
    )?;
    restore_restart(&mut replacement, &std::fs::File::open(spec.handoff)?)?;
    Ok(SessionId("restored".into()))
}

impl AttachedClient {
    fn restart(&mut self, target: RestartTarget) -> Option<RestartPlan> {
        framing::write(
            &mut self.stream,
            &ClientMessage::Restart {
                target,
                expected_session: self.session_id.clone(),
                expected_instance: self.server_instance.clone(),
            },
        )
        .unwrap();
        loop {
            match receive(&mut self.reader) {
                ServerMessage::RestartDenied { .. } => return None,
                ServerMessage::RestartReady { plan } => {
                    assert_eq!(self.reader.read(&mut [0]).unwrap(), 0);
                    return Some(plan);
                }
                ServerMessage::Delta { delta, .. } => delta.apply(&mut self.state),
                message => panic!("unexpected restart response {message:?}"),
            }
        }
    }

    fn split(&mut self) {
        framing::write(
            &mut self.stream,
            &ClientMessage::Command {
                request_id: RequestId(1),
                server_instance: self.server_instance.clone(),
                action: focused_invocation(&self.state, "vsplit"),
            },
        )
        .unwrap();
        self.expect_applied();
    }

    fn command_result(&mut self, sequence: u64, action: CommandAction) -> CommandOutcome {
        let request_id = RequestId(sequence);
        framing::write(
            &mut self.stream,
            &ClientMessage::Command {
                request_id,
                server_instance: self.server_instance.clone(),
                action,
            },
        )
        .unwrap();
        self.receive_command(request_id)
    }

    fn expect_applied(&mut self) {
        assert_eq!(self.receive_command(RequestId(1)), CommandOutcome::Applied);
    }

    fn acknowledge_result(&mut self, request_id: RequestId) {
        framing::write(
            &mut self.stream,
            &ClientMessage::ResultAck {
                request_id,
                server_instance: self.server_instance.clone(),
            },
        )
        .unwrap();
    }

    fn receive_command(&mut self, request_id: RequestId) -> CommandOutcome {
        loop {
            match receive(&mut self.reader) {
                ServerMessage::Delta { delta, .. } => delta.apply(&mut self.state),
                ServerMessage::CommandResult {
                    request_id: id,
                    result: OperationResult::Completed { outcome, .. },
                    ..
                } if id == request_id => return outcome,
                other => panic!("unexpected command response {other:?}"),
            }
        }
    }

    fn save_view(&mut self, view: WorkspaceView) {
        framing::write(&mut self.stream, &ClientMessage::SaveWorkspaceView { view }).unwrap();
        while !matches!(receive(&mut self.reader), ServerMessage::WorkspaceViewSaved) {}
    }

    fn quit_and_retain(mut self, sequence: u64) {
        let quit = focused_invocation(&self.state, "quit");
        assert_eq!(self.command_result(sequence, quit), CommandOutcome::Applied);
        let close = self
            .state
            .client_actions
            .iter()
            .find_map(|action| match action.kind {
                zess_protocol::ClientActionKind::Close {
                    buffer_id,
                    force: false,
                } => Some(CommandAction::ClientExit {
                    action_id: action.id,
                    buffer_id,
                }),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            self.command_result(sequence + 1, close),
            CommandOutcome::Applied
        );
        assert!(matches!(
            receive(&mut self.reader),
            ServerMessage::Detached {
                disposition: ClientExitDisposition::Retained
            }
        ));
    }

    fn lose_connection(mut self) {
        self.stream.shutdown(Shutdown::Write).unwrap();
        self.reader.read_to_end(&mut Vec::new()).unwrap();
    }

    fn detach(mut self) {
        framing::write(&mut self.stream, &ClientMessage::Detach).unwrap();
        while !matches!(receive(&mut self.reader), ServerMessage::Detached { .. }) {}
    }
}

#[test]
fn restarting_a_client_preserves_edits_and_layout_and_accepts_new_request_sequences() {
    let mut server = Server::start("stop-if-unused");
    let mut first = server.attach("editor", AttachOptions::default());
    let buffer = first.state.workspace.current.unwrap();
    first.split();
    assert_eq!(first.state.layout.len(), 2);
    assert!(first.restart(RestartTarget::Client).is_none());
    framing::write(
        &mut first.stream,
        &ClientMessage::QueryOperation {
            request_id: RequestId(1),
            server_instance: first.server_instance.clone(),
        },
    )
    .unwrap();
    first.expect_applied();
    first.acknowledge_result(RequestId(1));
    documents::first_insert(&mut first.stream, &mut first.reader, buffer, "one");
    assert!(matches!(
        first.restart(RestartTarget::Client),
        Some(RestartPlan::Client)
    ));
    let mut next = server.attach(
        "editor",
        AttachOptions {
            expected_session: Some(first.session_id),
            ..AttachOptions::default()
        },
    );
    assert_eq!(next.server_instance, first.server_instance);
    assert_eq!(next.context_epoch, first.context_epoch);
    assert_eq!(next.state.layout.len(), 2);
    next.split();
    assert_eq!(next.state.layout.len(), 3);
    next.acknowledge_result(RequestId(1));
    documents::first_insert(&mut next.stream, &mut next.reader, buffer, "two");
    let document = documents::read_document(&mut next.stream, &mut next.reader, buffer);
    assert_eq!(document.text, "twoone");
    assert!(matches!(
        next.restart(RestartTarget::Session),
        Some(RestartPlan::Session { .. })
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
}

#[test]
fn protocol_replacement_cannot_take_over_an_unsaved_document_without_force() {
    let server = Server::start("keep");
    let mut editor = server.attach("editor", AttachOptions::default());
    let buffer = editor.state.workspace.current.unwrap();
    documents::first_insert(&mut editor.stream, &mut editor.reader, buffer, "draft");
    editor.detach();
    let ServerMessage::Status {
        session_id,
        server_instance,
        attached: false,
        modified: true,
        ..
    } = server.status()
    else {
        panic!("the detached session should contain the draft");
    };
    let (mut stream, mut reader) = server.connect();
    framing::write(
        &mut stream,
        &ClientMessage::PrepareRestart {
            protocol_version: zess_protocol::PROTOCOL_VERSION - 1,
            program: std::env::current_exe().unwrap(),
            expected_session: session_id,
            expected_instance: server_instance,
            force: false,
            allow_attached: false,
            config: None,
        },
    )
    .unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Rejected { .. }
    ));
    let mut resumed = server.attach("editor", AttachOptions::default());
    let document = documents::read_document(&mut resumed.stream, &mut resumed.reader, buffer);
    assert_eq!(document.text, "draft");
}

#[test]
fn session_restart_rechecks_identity_and_other_attachments_before_stopping() {
    let mut server = Server::start("keep");
    let mut client = server.attach("editor", AttachOptions::default());
    let session = client.session_id.clone();
    client.session_id = SessionId("stale".into());
    assert!(client.restart(RestartTarget::Session).is_none());
    client.session_id = session;
    let instance = client.server_instance.clone();
    client.server_instance = ServerInstanceId("stale".into());
    assert!(client.restart(RestartTarget::Session).is_none());
    client.server_instance = instance;
    let mut other = server.attach("peer", AttachOptions::default());
    assert!(client.restart(RestartTarget::Session).is_none());
    assert!(matches!(
        other.restart(RestartTarget::Client),
        Some(RestartPlan::Client)
    ));
    assert!(matches!(
        client.restart(RestartTarget::Session),
        Some(RestartPlan::Session { session_id }) if session_id.0 == "restored"
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
}

fn input_draft() -> WorkspaceDraft {
    WorkspaceDraft {
        layer_id: 1,
        target: zess_protocol::workspace_view::WorkspaceDraftTarget::Page {
            purpose: "commit-message".into(),
            inline: false,
        },
        text: "work in progress".into(),
        position: DocumentViewState {
            ranges: vec![TextRange { anchor: 0, head: 0 }],
            primary: 0,
            mode: "insert".into(),
            scroll: 0,
            horizontal_scroll: 0,
            wrapped_anchor: None,
        },
    }
}

#[test]
fn a_terminal_attaching_during_client_restart_cannot_inherit_the_restarting_clients_draft() {
    let server = Server::start("keep");
    let mut first = server.attach("editor", AttachOptions::default());
    let saved = WorkspaceView {
        draft: Some(input_draft()),
        ..WorkspaceView::default()
    };
    first.save_view(saved.clone());
    first.detach();

    // Reattaching the previous owner must also consume its offer to share the layout.
    let mut owner = server.attach("editor", AttachOptions::default());
    assert!(matches!(
        owner.restart(RestartTarget::Client),
        Some(RestartPlan::Client)
    ));
    let mut peer = server.attach("peer", AttachOptions::default());
    assert!(peer.workspace_view.is_none());
    assert!(peer.restart(RestartTarget::Session).is_none());
    let resumed = server.attach(
        "editor",
        AttachOptions {
            expected_session: Some(owner.session_id),
            ..AttachOptions::default()
        },
    );
    assert_eq!(resumed.workspace_view, Some(saved));
}

fn interactive(server: &Server, client: &str) -> AttachedClient {
    server.attach(
        client,
        AttachOptions {
            initial_documents: true,
            ..AttachOptions::default()
        },
    )
}

fn review_queue(body: &str) -> WorkspaceView {
    use zess_plugin::review::{ReviewDraft, ReviewDraftTarget, ReviewQuote, ReviewSource};

    WorkspaceView {
        review_drafts: vec![ReviewDraft {
            target: ReviewDraftTarget::New(ReviewQuote {
                source: ReviewSource::Document {
                    path: "file".into(),
                },
                start_line: 1,
                end_line: 1,
                code: "line".into(),
            }),
            body: body.into(),
        }],
        ..WorkspaceView::default()
    }
}

fn review_editor() -> WorkspaceView {
    let mut view = review_queue("editing");
    let target = view.review_drafts.pop().unwrap().target;
    view.draft = Some(WorkspaceDraft {
        target: zess_protocol::workspace_view::WorkspaceDraftTarget::Review(target),
        ..input_draft()
    });
    view
}

#[test]
fn a_deferred_page_draft_keeps_its_layout_until_an_interactive_terminal_can_resume_it() {
    use zess_protocol::workspace_view::{Axis, DocumentPanes};

    let mut server = Server::start("stop-if-unused");
    let mut reviewer = interactive(&server, "reviewer");
    let mut plugin = interactive(&server, "plugin");
    let review = review_editor();
    reviewer.save_view(review.clone());
    let mut panes = DocumentPanes::new(
        plugin.state.focused_view.unwrap(),
        plugin.state.workspace.current.unwrap(),
    );
    panes.split(Axis::Vertical);
    let page = WorkspaceView {
        draft: Some(input_draft()),
        text_panes: Some(panes),
        ..WorkspaceView::default()
    };
    plugin.save_view(page.clone());
    reviewer.detach();
    plugin.detach();

    let mut editor = interactive(&server, "review-resumed");
    assert_eq!(editor.workspace_view, Some(review));
    // A lost detach acknowledgement can cause the original owner to reconnect
    // and repeat the request while the review editor is still in use.
    let retry = interactive(&server, "plugin");
    assert_eq!(retry.workspace_view.as_ref(), Some(&page));
    retry.detach();
    let peer = interactive(&server, "peer");
    assert!(peer.workspace_view.is_none());
    peer.detach();
    editor.save_view(WorkspaceView::default());
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));
    let exit = focused_invocation(&editor.state, "exit");
    let CommandAction::Invoke { target, .. } = &exit else {
        unreachable!()
    };
    let stop = CommandAction::StopSession {
        target: target.clone(),
    };
    assert!(matches!(
        editor.command_result(1, stop),
        CommandOutcome::Failed { .. }
    ));
    assert!(matches!(
        editor.command_result(2, exit),
        CommandOutcome::Failed { .. }
    ));
    let (mut stream, mut reader) = server.connect();
    hello(&mut stream, &mut reader);
    framing::write(&mut stream, &ClientMessage::Stop { force: false }).unwrap();
    assert!(matches!(
        receive(&mut reader),
        ServerMessage::Rejected { .. }
    ));
    editor.quit_and_retain(3);

    let probe = server.attach("probe", AttachOptions::default());
    assert!(
        probe
            .workspace_view
            .as_ref()
            .is_none_or(|view| view.draft.is_none())
    );
    probe.detach();

    let claimed = interactive(&server, "plugin-resumed");
    assert_eq!(claimed.workspace_view.as_ref(), Some(&page));
    claimed.lose_connection();
    let other = interactive(&server, "other");
    assert!(
        other
            .workspace_view
            .as_ref()
            .is_none_or(|view| view.draft.is_none())
    );
    other.detach();

    let mut resumed = interactive(&server, "plugin-resumed");
    assert_eq!(resumed.workspace_view.as_ref(), Some(&page));
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));
    assert!(resumed.restart(RestartTarget::Session).is_none());
    resumed.save_view(WorkspaceView {
        draft: None,
        ..page
    });
    assert!(matches!(
        server.status(),
        ServerMessage::Status {
            modified: false,
            ..
        }
    ));
    assert!(matches!(
        resumed.restart(RestartTarget::Session),
        Some(RestartPlan::Session { .. })
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
}

#[test]
fn deferred_page_editors_resume_in_departure_order() {
    let server = Server::start("keep");
    let mut reviewer = interactive(&server, "reviewer");
    let mut first = interactive(&server, "first");
    reviewer.save_view(review_editor());
    let page = |text: &str| WorkspaceView {
        draft: Some(WorkspaceDraft {
            text: text.into(),
            ..input_draft()
        }),
        ..WorkspaceView::default()
    };
    first.save_view(page("one"));
    reviewer.detach();
    first.detach();

    let mut second = interactive(&server, "second");
    second.save_view(page("two"));
    second.detach();
    let mut one = interactive(&server, "one");
    assert_eq!(one.workspace_view, Some(page("one")));
    assert!(matches!(
        one.command_result(
            1,
            CommandAction::ForceClientExit {
                buffers: vec![],
                models: vec![]
            }
        ),
        CommandOutcome::Applied
    ));
    one.reader.read_to_end(&mut Vec::new()).unwrap();
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));

    let mut two = interactive(&server, "two");
    assert_eq!(two.workspace_view, Some(page("two")));
    two.save_view(WorkspaceView::default());
    assert!(matches!(
        server.status(),
        ServerMessage::Status {
            modified: false,
            ..
        }
    ));
    let returned = interactive(&server, "one");
    assert!(
        returned
            .workspace_view
            .is_none_or(|view| view.draft.is_none())
    );
}

#[test]
fn review_drafts_follow_explicit_detaches_in_order_while_a_peer_stays_connected() {
    let server = Server::start("keep");
    let mut first = interactive(&server, "first");
    let mut second = interactive(&server, "second");
    let mut peer = interactive(&server, "peer");
    let queued = review_queue("first");
    let editing = review_editor();
    first.save_view(queued.clone());
    second.save_view(editing.clone());
    first.detach();
    second.detach();

    let mut probe = server.attach("probe", AttachOptions::default());
    assert!(probe.workspace_view.is_none());
    for client in [&mut probe, &mut peer] {
        let result = client.command_result(
            1,
            CommandAction::PublishReview {
                drafts: queued.review_drafts.clone(),
            },
        );
        assert!(matches!(result, CommandOutcome::Failed { .. }));
    }

    let mut next = interactive(&server, "next");
    let last = interactive(&server, "last");
    assert_eq!(next.workspace_view, Some(queued));
    assert_eq!(last.workspace_view, Some(editing));
    assert!(interactive(&server, "extra").workspace_view.is_none());

    assert!(matches!(
        next.command_result(
            1,
            CommandAction::ForceClientExit {
                buffers: vec![],
                models: vec![],
            }
        ),
        CommandOutcome::Applied
    ));
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));
    next.reader.read_to_end(&mut Vec::new()).unwrap();
    let returned = interactive(&server, "next");
    assert!(
        returned
            .workspace_view
            .is_none_or(|view| view.review_drafts.is_empty())
    );
}

#[test]
fn lost_connections_keep_review_drafts_for_the_original_terminal() {
    let server = Server::start("keep");
    let mut owner = interactive(&server, "owner");
    let view = review_queue("private");
    owner.save_view(view.clone());
    let session = owner.session_id.clone();
    owner.lose_connection();
    let after = server.status();
    assert!(matches!(
        after,
        ServerMessage::Status {
            attached: false,
            modified: true,
            ..
        }
    ));
    let other = interactive(&server, "other");
    assert!(
        other
            .workspace_view
            .is_none_or(|view| view.review_drafts.is_empty())
    );
    let resumed = server.attach(
        "owner",
        AttachOptions {
            expected_session: Some(session),
            initial_documents: true,
            ..AttachOptions::default()
        },
    );
    assert_eq!(resumed.workspace_view, Some(view));
}

#[test]
fn a_peer_can_quit_but_cannot_stop_a_session_with_unpublished_review_work() {
    for view in [review_queue("queued"), review_editor()] {
        let server = Server::start("stop-if-unused");
        let mut owner = interactive(&server, "owner");
        let mut peer = interactive(&server, "peer");
        owner.save_view(view.clone());
        let native_exit = focused_invocation(&peer.state, "exit");
        let CommandAction::Invoke { target, .. } = &native_exit else {
            unreachable!()
        };
        let stop = CommandAction::StopSession {
            target: target.clone(),
        };
        assert!(matches!(
            peer.command_result(1, stop.clone()),
            CommandOutcome::Failed { .. }
        ));
        assert!(matches!(
            peer.command_result(2, native_exit),
            CommandOutcome::Failed { .. }
        ));
        owner.detach();
        assert!(matches!(
            peer.command_result(3, stop),
            CommandOutcome::Failed { .. }
        ));
        peer.quit_and_retain(4);
        let resumed = interactive(&server, "resumed");
        assert_eq!(resumed.workspace_view, Some(view));
    }
}

#[test]
fn a_replayed_publish_does_not_consume_a_later_identical_review_draft() {
    let server = Server::start("keep");
    let mut first = interactive(&server, "first");
    let view = review_queue("Check this");
    first.save_view(view.clone());
    first.detach();
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));

    let mut owner = interactive(&server, "owner");
    assert_eq!(owner.workspace_view.as_ref(), Some(&view));
    assert!(owner.restart(RestartTarget::Session).is_none());
    let publish = ClientMessage::Command {
        request_id: RequestId(1),
        server_instance: owner.server_instance.clone(),
        action: CommandAction::PublishReview {
            drafts: view.review_drafts.clone(),
        },
    };
    framing::write(&mut owner.stream, &publish).unwrap();
    owner.expect_applied();
    owner.detach();
    assert!(matches!(
        server.status(),
        ServerMessage::Status {
            modified: false,
            ..
        }
    ));

    let mut resumed = interactive(&server, "owner");
    assert!(
        resumed
            .workspace_view
            .as_ref()
            .unwrap()
            .review_drafts
            .is_empty()
    );
    resumed.expect_applied();
    resumed.save_view(view);
    framing::write(&mut resumed.stream, &publish).unwrap();
    resumed.expect_applied();
    assert!(matches!(
        server.status(),
        ServerMessage::Status { modified: true, .. }
    ));
}

#[test]
fn an_input_draft_blocks_session_restart_until_the_terminal_that_resumed_it_clears_it() {
    let mut server = Server::start("keep");
    let mut first = server.attach("first", AttachOptions::default());
    let draft = input_draft();
    first.save_view(WorkspaceView {
        draft: Some(draft.clone()),
        ..WorkspaceView::default()
    });
    first.detach();

    let mut next = server.attach("next", AttachOptions::default());
    assert_eq!(
        next.workspace_view.as_ref().unwrap().draft.as_ref(),
        Some(&draft)
    );
    assert!(next.restart(RestartTarget::Session).is_none());
    let mut peer = server.attach("peer", AttachOptions::default());
    next.detach();
    assert!(peer.restart(RestartTarget::Session).is_none());
    peer.detach();

    let mut resumed = server.attach("next", AttachOptions::default());
    assert_eq!(resumed.workspace_view.take().unwrap().draft, Some(draft));
    resumed.save_view(WorkspaceView::default());
    assert!(matches!(
        resumed.restart(RestartTarget::Session),
        Some(RestartPlan::Session { .. })
    ));
    server.thread.take().unwrap().join().unwrap().unwrap();
}
