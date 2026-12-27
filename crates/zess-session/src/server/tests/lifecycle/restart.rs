use super::*;
use zess_protocol::{
    TextRange,
    workspace_view::{DocumentViewState, WorkspaceDraft},
};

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
        self.expect_split_result();
    }

    fn expect_split_result(&mut self) {
        loop {
            match receive(&mut self.reader) {
                ServerMessage::CommandResult {
                    request_id: RequestId(1),
                    result:
                        OperationResult::Completed {
                            outcome: CommandOutcome::Applied,
                            ..
                        },
                    ..
                } => return,
                ServerMessage::Delta { delta, .. } => delta.apply(&mut self.state),
                message => panic!("unexpected split response {message:?}"),
            }
        }
    }

    fn save_view(&mut self, view: WorkspaceView) {
        framing::write(&mut self.stream, &ClientMessage::SaveWorkspaceView { view }).unwrap();
        while !matches!(receive(&mut self.reader), ServerMessage::WorkspaceViewSaved) {}
    }

    fn detach(mut self) {
        framing::write(&mut self.stream, &ClientMessage::Detach).unwrap();
        while !matches!(receive(&mut self.reader), ServerMessage::Detached { .. }) {}
    }
}

#[test]
fn restarting_a_client_preserves_edits_and_layout_and_accepts_new_request_sequences() {
    let server = Server::start("stop-if-unused");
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
    first.expect_split_result();
    framing::write(
        &mut first.stream,
        &ClientMessage::ResultAck {
            request_id: RequestId(1),
            server_instance: first.server_instance.clone(),
        },
    )
    .unwrap();
    documents::first_insert(&mut first.stream, &mut first.reader, buffer, "one");
    assert!(first.restart(RestartTarget::Session).is_none());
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
    documents::first_insert(&mut next.stream, &mut next.reader, buffer, "two");
    let document = documents::read_document(&mut next.stream, &mut next.reader, buffer);
    assert_eq!(document.text, "twoone");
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
    let Some(RestartPlan::Session {
        workspace,
        name,
        config,
    }) = client.restart(RestartTarget::Session)
    else {
        panic!("the last terminal should be able to restart a clean session");
    };
    assert_eq!(workspace, server.root.canonicalize().unwrap());
    assert_eq!(name.as_deref(), Some("work"));
    assert_eq!(config, Some(server.root.join("init.w")));
    server.thread.take().unwrap().join().unwrap().unwrap();
}

fn input_draft() -> WorkspaceDraft {
    WorkspaceDraft {
        purpose: "commit-message".into(),
        text: "work in progress".into(),
        inline: false,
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
