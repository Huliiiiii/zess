use serde_json::Value;
use zess_protocol::document::DocumentChange;
use zess_protocol::{ClientActionKind, CommandAction, CommandOutcome, CommandTarget};

use super::super::{Session, tests::Fixture};

fn open_notes(session: &mut Session, initial: &str) -> u64 {
    let buffer_id = session.snapshot().workspace.current.unwrap();
    let open = CommandAction::Invoke {
        target: CommandTarget::Document { buffer_id },
        name: "notes@edit".into(),
        argument: Value::String(initial.to_owned()),
        document: None,
    };
    assert_eq!(
        session.begin_operation("open", &open),
        Some(CommandOutcome::Applied)
    );
    let ClientActionKind::OpenFileLayer { buffer_id } =
        session.client_state.client_actions.pop().unwrap().kind
    else {
        panic!("opening the draft must create a document editor");
    };
    buffer_id
}

fn notes_session(fixture: &Fixture) -> Session {
    let config = fixture.write(
        "init.scm",
        r#"
        (register-plugin "notes"
          (lambda (plugin)
            (register-command plugin "edit" 'workspace "Edit note"
              (lambda (initial)
                (request-open-draft plugin "note" initial "save" (obj 'source initial))))
            (register-api plugin "save"
              (lambda (draft)
                (plugin-transaction plugin
                  (lambda (tx)
                    (transaction-set! tx 'saved (draft-text draft))
                    (transaction-set! tx 'reference (get (draft-context draft) 'source))
                    (transaction-set! tx 'version (draft-version draft))
                    (transaction-set! tx 'document (draft-id draft))))))
            (register-api plugin "read"
              (lambda (_)
                (string-append (plugin-state plugin 'reference "") (plugin-state plugin 'saved ""))))
            (register-command plugin "release" 'workspace "Release note"
              (lambda (_)
                (request-release-draft plugin "note"
                  (plugin-state plugin 'document 0)
                  (plugin-state plugin 'version 0))))))
        "#,
    );
    let mut session = fixture.session(&[]);
    session.config = Some(config);
    session.reload().unwrap();
    session
}

#[test]
fn input_hooks_open_drafts_without_sending_private_requests_to_the_client() {
    use zess_protocol::editor_events::{EditorEvent, EventSource};

    let fixture = Fixture::new();
    let config = fixture.write(
        "init.w",
        r#"
register-plugin "notes"
  lambda : plugin
    register-api plugin "save" : lambda (draft) null
    register-event "input"
      lambda : input
        request-open-draft plugin "note" (get input 'key) "save"
"#,
    );
    let mut session = Session::new(config.parent().unwrap().to_owned(), &[], Some(config)).unwrap();
    let view = &session.snapshot().views[0];
    let action = CommandAction::Observe {
        source: EventSource::View {
            view_id: view.view_id,
            buffer_id: view.buffer_id,
        },
        event: EditorEvent::Input { key: "k".into() },
    };
    assert_eq!(
        session.begin_operation("input", &action),
        Some(CommandOutcome::Applied)
    );
    let ClientActionKind::OpenFileLayer { buffer_id } = session.client_state.client_actions[0].kind
    else {
        panic!("expected an editor for the shared draft");
    };
    assert_eq!(session.document(buffer_id).unwrap().text(), "k");
}

#[test]
fn reload_can_retire_an_untouched_draft_after_the_last_editor_closes() {
    let fixture = Fixture::new();
    let mut session = notes_session(&fixture);
    session.select_client("first", None);
    let id = open_notes(&mut session, "template");
    session.select_client("second", None);
    assert_eq!(open_notes(&mut session, "other"), id);
    session.config = None;
    session.close_page_document(id, false).unwrap();
    assert!(session.reload().is_err());
    session.select_client("first", None);
    session.close_page_document(id, false).unwrap();
    session.reload().unwrap();
    assert!(session.document(id).is_none());
}

#[test]
fn a_missing_save_handler_leaves_the_previous_configuration_able_to_save() {
    let fixture = Fixture::new();
    let mut session = notes_session(&fixture);
    let id = open_notes(&mut session, "note");
    let (version, _) = session
        .edit_document(
            id,
            &[DocumentChange {
                start: 4,
                end: 4,
                insert: "!".into(),
            }],
            None,
        )
        .unwrap();
    session.close_page_document(id, true).unwrap();
    session.config = None;
    assert!(session.reload().is_err());
    assert_eq!(open_notes(&mut session, "default"), id);
    assert_eq!(session.document_snapshot(id).unwrap().text, "note!");
    session.save_document(id, version, None).unwrap();
    session.close_page_document(id, false).unwrap();
    assert!(session.reload().is_err());
}

#[test]
fn clients_share_edits_but_only_the_confirmed_version_reaches_the_plugin() {
    let fixture = Fixture::new();
    let mut session = notes_session(&fixture);
    session.select_client("first", None);
    let id = open_notes(&mut session, "seed");
    let stale = session.document(id).unwrap().document_version();
    assert!(!session.modified());
    assert!(!session.snapshot().workspace.buffers.contains(&id));

    session.select_client("second", None);
    assert!(!session.document_visible_to_client(id));
    assert_eq!(open_notes(&mut session, "other seed"), id);
    let (version, _) = session
        .edit_document(
            id,
            &[DocumentChange {
                start: 0,
                end: 4,
                insert: "共享".into(),
            }],
            None,
        )
        .unwrap();
    session.close_page_document(id, true).unwrap();
    assert!(session.restart_workspace(None, false).is_err());

    session.select_client("first", None);
    assert_eq!(session.document_snapshot(id).unwrap().text, "共享");
    assert!(session.save_document(id, stale, None).is_err());
    assert!(session.save_document(id, version, Some("note")).is_err());
    assert!(!session.workspace.join("note").exists());
    assert!(session.document(id).unwrap().modified());
    assert_eq!(
        session
            .scripts
            .as_mut()
            .unwrap()
            .api::<_, String>("notes@read", false)
            .unwrap(),
        ""
    );
    session.save_document(id, version, None).unwrap();
    session.close_page_document(id, false).unwrap();
    session.reload().unwrap();
    assert_eq!(
        session
            .scripts
            .as_mut()
            .unwrap()
            .api::<_, String>("notes@read", false)
            .unwrap(),
        "seed共享"
    );
    assert!(
        !session
            .restart_workspace(None, false)
            .unwrap()
            .documents
            .contains_key(&id)
    );

    session.select_client("second", None);
    assert_eq!(open_notes(&mut session, "discarded"), id);
    assert_eq!(session.document_snapshot(id).unwrap().text, "共享");
    let buffer_id = session.snapshot().workspace.current.unwrap();
    let release = CommandAction::Invoke {
        target: CommandTarget::Document { buffer_id },
        name: "notes@release".into(),
        argument: Value::Null,
        document: None,
    };
    assert!(matches!(
        session.begin_operation("release-active", &release),
        Some(CommandOutcome::Failed { .. })
    ));
    session.close_page_document(id, false).unwrap();
    assert_eq!(
        session.begin_operation("release", &release),
        Some(CommandOutcome::Applied)
    );
    assert!(session.document(id).is_none());
}
