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
