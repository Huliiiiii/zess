use zess_protocol::{
    CommandAction, CommandOutcome, TextRange,
    document::DocumentHistoryAction,
    resource::{PageCommandInput, PageId, PageInput, PageSource, ResourceRequest},
};

use super::*;
use crate::editor::tests::Fixture;

const COMMANDS: &str = r#"
define saved #f
define tracked #f
register-command "substitute" 'workspace "Replace both selections"
  lambda : argument
    let*
      : page : current-page
        selected : selection page
        ranges : selection-ranges selected
        doc : snapshot : page-buffer page
      set! saved selected
      set! tracked : track-selection : snapshot-range doc 8 9
      edit
        list
          replace (cadr ranges) "beta"
          replace (car ranges) "A"
      list (view-id (page-view page)) (selection-primary-index selected) (range-anchor (car ranges))
register-command "inspect-saved" 'workspace "Read the snapshot and the tracked range"
  lambda : argument
    list (selection-text saved) (selection-text (tracked-selection tracked)) (range-head (tracked-selection tracked))
register-command "reuse-saved" 'workspace "Try a stale selection"
  lambda : argument
    edit : replace saved "X"
register-command "overlap" 'workspace "Submit overlapping changes"
  lambda : argument
    let
      : doc : snapshot : page-buffer : current-page
      edit : replace (snapshot-range doc 0 3) "X"
      edit : replace (snapshot-range doc 2 4) "Y"
register-command "out-of-bounds" 'workspace "Submit a change past the end"
  lambda : argument
    let
      : doc : snapshot : page-buffer : current-page
      edit : replace (snapshot-range doc 0 1) "X"
      edit : replace (snapshot-range doc 1 11) "Y"
"#;

#[test]
fn document_commands_use_the_invoking_view_and_commit_one_undoable_batch() {
    let fixture = Fixture::new();
    let path = fixture.write("note", "甲aa 乙bb 末");
    let config = fixture.write("init.w", COMMANDS);
    let mut session = Session::new(path.parent().unwrap().into(), &[path], Some(config)).unwrap();
    session.select_client("split", None);
    let view = &session.snapshot().views[0];
    let buffer_id = view.buffer_id;
    let version = session.document(buffer_id).unwrap().document_version();
    let selection = DocumentSelection {
        ranges: vec![
            TextRange { anchor: 3, head: 1 },
            TextRange { anchor: 5, head: 7 },
        ],
        primary: 1,
    };
    let command = |name: &str, version| CommandAction::Invoke {
        name: name.into(),
        argument: Value::Null,
        target: CommandTarget::View {
            view_id: view.view_id,
            buffer_id,
        },
        document: Some(ScriptDocument {
            version,
            origin: DocumentOrigin {
                view_id: 107,
                selection: selection.clone(),
            },
        }),
    };

    assert_eq!(
        session.begin_operation("edit", &command("substitute", version)),
        Some(CommandOutcome::Message {
            message: "[107,1,3]".into()
        })
    );
    let edited = session.document_snapshot(buffer_id).unwrap();
    assert_eq!(edited.text, "甲A 乙beta 末");
    assert_eq!(edited.history.revisions[0].before, selection);
    assert!(edited.history.pending.is_none());
    assert_eq!(
        session.begin_operation("inspect", &command("inspect-saved", edited.version)),
        Some(CommandOutcome::Message {
            message: json!([["aa", "bb"], ["末"], 10]).to_string()
        })
    );
    for (name, base) in [
        ("substitute", version),
        ("reuse-saved", edited.version),
        ("overlap", edited.version),
        ("out-of-bounds", edited.version),
    ] {
        assert!(matches!(
            session.begin_operation(name, &command(name, base)),
            Some(CommandOutcome::Failed { .. })
        ));
        assert_eq!(session.document_snapshot(buffer_id).unwrap(), edited);
    }
    session
        .change_document_history(buffer_id, &DocumentHistoryAction::Undo)
        .unwrap();
    assert_eq!(session.document(buffer_id).unwrap().text(), "甲aa 乙bb 末");
    session
        .buffers
        .get_mut(&buffer_id)
        .unwrap()
        .text()
        .unwrap()
        .set_readonly(true);
    let readonly = session.document_snapshot(buffer_id).unwrap();
    assert!(matches!(
        session.begin_operation("read-only", &command("substitute", readonly.version)),
        Some(CommandOutcome::Failed { .. })
    ));
    assert_eq!(session.document_snapshot(buffer_id).unwrap(), readonly);
}

#[test]
fn a_page_command_reads_the_invoking_subscription_and_its_item_selection() {
    let fixture = Fixture::new();
    let config = fixture.write(
        "init.w",
        r#"
require "zess/buffer"
register-command "inspect-items" 'workspace "Read item IDs"
  lambda : argument
    let*
      : page : current-page
        items : selection page
      list (buffer-id (page-buffer page)) (view-id (page-view page)) (selection-primary items) (selection-selected items)
"#,
    );
    let mut session = Session::new(config.parent().unwrap().into(), &[], Some(config)).unwrap();
    session.handle_resource(ResourceRequest::Subscribe {
        subscription_id: 91,
        page_id: PageId {
            context_epoch: 0,
            sequence: 11,
        },
        clone_from: None,
        source: PageSource {
            kind: "files".into(),
            argument: Value::Null,
        },
        input: PageInput {
            generation: 0,
            selection: ItemSelection::default(),
            register: None,
            mode: "normal".into(),
            filter: None,
            source_buffer: None,
            width: 40,
            active: true,
            preview_width: 39,
            preview_height: 22,
        },
    });
    let page = session
        .take_resource_updates()
        .into_iter()
        .find_map(|update| update.metadata)
        .unwrap();
    let command = CommandAction::Invoke {
        name: "inspect-items".into(),
        argument: Value::Null,
        target: CommandTarget::Page {
            subscription_id: 91,
            input: PageCommandInput {
                selection: ItemSelection {
                    primary: Some("b".into()),
                    selected: vec!["a".into(), "b".into()],
                    anchor: Some("a".into()),
                },
                ..Default::default()
            },
        },
        document: None,
    };
    assert_eq!(
        session.begin_operation("inspect-items", &command),
        Some(CommandOutcome::Message {
            message: json!([page.buffer_id, page.view_id, "b", ["a", "b"]]).to_string()
        })
    );
}

#[test]
fn a_failing_subscriber_cannot_edit_the_publishing_commands_document() {
    let fixture = Fixture::new();
    let path = fixture.write("note", "note");
    let config = fixture.write(
        "init.w",
        r#"
define delivered #f
define selected #f
register-plugin "alerts"
  lambda : plugin
    register-command "send-alert" 'workspace "Publish an alert"
      lambda : input
        set! selected : selection : current-page
        publish plugin "received" #t
        . delivered
subscribe-event "alerts@received"
  lambda : payload
    set! delivered payload
    edit : replace selected "changed"
    error "subscriber failed"
"#,
    );
    let mut session = Session::new(path.parent().unwrap().into(), &[path], Some(config)).unwrap();
    let buffer = session.snapshot().views[0].buffer_id;
    let before = session.document_snapshot(buffer).unwrap();
    session.command("send-alert").unwrap();
    assert_eq!(session.client_state.status.to_string(), "true");
    assert_eq!(session.document_snapshot(buffer).unwrap(), before);
}

#[test]
fn document_views_are_local_to_the_invoking_terminal() {
    let fixture = Fixture::new();
    let path = fixture.write("note", "text");
    let config = fixture.write(
        "init.w",
        r#"
define first-page #f
register-command "remember-page" 'workspace "Save the page reference"
  lambda : input
    set! first-page : current-page
    . null
register-command "compare-page" 'workspace "Compare the page and its objects"
  lambda : input
    let
      : page : current-page
      list
        equal? first-page page
        equal? (page-buffer first-page) (page-buffer page)
        equal? (page-view first-page) (page-view page)
register-command "read-first" 'workspace "Read the first page selection"
  lambda : input
    selection-text : selection first-page
"#,
    );
    let mut session = Session::new(path.parent().unwrap().into(), &[path], Some(config)).unwrap();
    session.select_client("left", None);
    let buffer_id = session.snapshot().views[0].buffer_id;
    let version = session.document(buffer_id).unwrap().document_version();
    let invoke = |name: &str| CommandAction::Invoke {
        name: name.into(),
        argument: Value::Null,
        target: CommandTarget::Document { buffer_id },
        document: Some(ScriptDocument {
            version,
            origin: DocumentOrigin {
                view_id: 1,
                selection: DocumentSelection {
                    ranges: vec![TextRange { anchor: 0, head: 1 }],
                    primary: 0,
                },
            },
        }),
    };
    assert_eq!(
        session.begin_operation("remember", &invoke("remember-page")),
        Some(CommandOutcome::Applied)
    );
    session.select_client("right", Some(buffer_id));
    assert_eq!(
        session.begin_operation("compare", &invoke("compare-page")),
        Some(CommandOutcome::Message {
            message: "[false,true,false]".into(),
        })
    );
    assert!(matches!(
        session.begin_operation("read", &invoke("read-first")),
        Some(CommandOutcome::Failed { .. })
    ));
    session.select_client("left", None);
    assert_eq!(
        session.begin_operation("compare", &invoke("compare-page")),
        Some(CommandOutcome::Message {
            message: "[true,true,true]".into(),
        })
    );
}
