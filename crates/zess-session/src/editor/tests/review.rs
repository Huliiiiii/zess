use super::*;
use zess_plugin::review::{
    IndexRepresentation, ReviewDraft, ReviewDraftTarget, ReviewQuote, ReviewSource,
};
use zess_protocol::{CommandAction, CommandOutcome};

fn jump(session: &mut Session, source: ReviewSource, code: &str) -> CommandOutcome {
    let draft = ReviewDraft {
        target: ReviewDraftTarget::New(ReviewQuote {
            source,
            start_line: 2,
            end_line: 2,
            code: code.to_owned(),
        }),
        body: "Check this line".into(),
    };
    let thread = session
        .builtins
        .review
        .borrow_mut()
        .publish(vec![draft])
        .unwrap()[0];
    assert!(
        session
            .begin_operation("jump", &CommandAction::OpenReviewSource { thread })
            .is_none()
    );
    wait_until(session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    session.take_operation_completions().pop().unwrap().1
}

#[test]
fn review_navigation_respects_the_quoted_revision_even_when_other_sides_have_matching_lines() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "-q"]);
    let path = fixture.write("note", "original\nsame\n");
    git(&fixture, &["add", "note"]);
    git(&fixture, &["commit", "-qm", "initial"]);
    fixture.write("note", "staged\nsame\n");
    git(&fixture, &["add", "note"]);
    fixture.write("note", "worktree\nsame\n");
    let mut session = fixture.session(&[path]);

    for (source, expected) in [
        (
            ReviewSource::Head {
                path: "note".into(),
            },
            "original\nsame\n",
        ),
        (
            ReviewSource::Index {
                path: "note".into(),
                representation: IndexRepresentation::Blob,
            },
            "staged\nsame\n",
        ),
        (
            ReviewSource::Worktree {
                path: "note".into(),
            },
            "worktree\nsame\n",
        ),
    ] {
        let readonly = !matches!(source, ReviewSource::Worktree { .. });
        let CommandOutcome::ReviewSourceOpened {
            buffer_id,
            start_line: 2,
            end_line: 2,
            ..
        } = jump(&mut session, source, "same\n")
        else {
            panic!("expected verified review source")
        };
        let document = session.document(buffer_id).unwrap();
        assert_eq!(document.text(), expected);
        assert_eq!(document.readonly(), readonly);
    }
}

#[test]
fn index_review_navigation_preserves_quoted_line_endings_across_filter_changes() {
    let fixture = Fixture::new();
    git(&fixture, &["init", "-q"]);
    fixture.write(".gitattributes", "note text eol=crlf\n");
    let path = fixture.write("note", "first\r\nquoted\r\n");
    git(&fixture, &["add", "note"]);
    let mut session = fixture.session(&[]);
    let index = |representation| ReviewSource::Index {
        path: "note".into(),
        representation,
    };

    for (representation, quote, expected) in [
        (
            IndexRepresentation::Worktree,
            "quoted\r\n",
            "first\r\nquoted\r\n",
        ),
        (IndexRepresentation::Blob, "quoted\n", "first\nquoted\n"),
    ] {
        let CommandOutcome::ReviewSourceOpened { buffer_id, .. } =
            jump(&mut session, index(representation), quote)
        else {
            panic!("expected verified Index source")
        };
        assert_eq!(session.document(buffer_id).unwrap().text(), expected);
    }

    fs::remove_file(path).unwrap();
    fixture.write(".gitattributes", "note text eol=lf\n");
    let before = session.snapshot();
    let stale = jump(
        &mut session,
        index(IndexRepresentation::Worktree),
        "quoted\r\n",
    );
    assert!(matches!(stale, CommandOutcome::Failed { .. }));
    assert_eq!(session.snapshot().buffers, before.buffers);

    let CommandOutcome::ReviewSourceOpened { buffer_id, .. } = jump(
        &mut session,
        index(IndexRepresentation::Worktree),
        "quoted\n",
    ) else {
        panic!("expected the updated Index source for the deleted file")
    };
    assert_eq!(
        session.document(buffer_id).unwrap().text(),
        "first\nquoted\n"
    );
}

#[test]
fn stale_review_lines_do_not_open_a_document_even_if_the_text_moved() {
    let fixture = Fixture::new();
    fixture.write("note", "quoted\nchanged\n");
    let mut session = fixture.session(&[]);
    let before = session.snapshot();
    let outcome = jump(
        &mut session,
        ReviewSource::Document {
            path: "note".into(),
        },
        "quoted\n",
    );
    assert!(matches!(outcome, CommandOutcome::Failed { .. }));
    assert_eq!(session.snapshot().buffers, before.buffers);
    assert_eq!(session.snapshot().client_actions, before.client_actions);
}

#[cfg(unix)]
#[test]
fn review_navigation_rejects_matching_text_outside_the_workspace() {
    let outside = Fixture::new();
    outside.write("note", "first\nquoted\n");
    let fixture = Fixture::new();
    std::os::unix::fs::symlink(&outside.0, fixture.0.join("link")).unwrap();
    let mut session = fixture.session(&[]);
    let before = session.snapshot();
    let outcome = jump(
        &mut session,
        ReviewSource::Worktree {
            path: "link/note".into(),
        },
        "quoted\n",
    );
    assert!(matches!(outcome, CommandOutcome::Failed { .. }));
    assert_eq!(session.snapshot().buffers, before.buffers);
}

#[test]
fn a_script_can_reopen_frozen_lines_from_an_unsaved_document() {
    let fixture = Fixture::new();
    let path = fixture.write("note", "first\nlast");
    let config = fixture.write(
        "init.w",
        r#"
require "zess/ui"
define saved #f
register-command "remember" 'workspace "Remember selected lines"
  selected-lines
    lambda : input
      set! saved : get input 'selected_lines
      . null
register-command "revisit" 'workspace "Open remembered lines"
  lambda : input
    request-open-source saved
"#,
    );
    let mut session = Session::new(fixture.0.clone(), &[path], Some(config)).unwrap();
    let buffer_id = session.snapshot().views[0].buffer_id;
    let target = zess_protocol::CommandTarget::Document { buffer_id };
    for key in ["i", "!", "Esc"] {
        session.input(key);
    }
    let save = CommandAction::Invoke {
        document: None,
        target: target.clone(),
        name: "remember".into(),
        argument: json!({"selected_lines": {
            "source": {"kind": "document", "path": "note"},
            "start_line": 1, "end_line": 1, "code": "!first\n"
        }}),
    };
    assert_eq!(
        session.begin_operation("save", &save),
        Some(CommandOutcome::Applied)
    );
    session.input("j");
    let revisit = CommandAction::Invoke {
        document: None,
        target: target.clone(),
        name: "revisit".into(),
        argument: json!({}),
    };
    let Some(CommandOutcome::ClientRequest { request }) =
        session.begin_operation("revisit", &revisit)
    else {
        panic!("the script should return a source request");
    };
    let action = CommandAction::Request { target, request };
    let action = serde_json::from_value(serde_json::to_value(action).unwrap()).unwrap();
    assert!(session.begin_operation("open", &action).is_none());
    wait_until(&mut session, |session| {
        !session.client_state.operation_completions.is_empty()
    });
    assert_eq!(
        session.take_operation_completions(),
        [(
            "open".into(),
            CommandOutcome::ReviewSourceOpened {
                buffer_id,
                version: session.document(buffer_id).unwrap().document_version(),
                start_line: 1,
                end_line: 1,
            }
        )]
    );
}
