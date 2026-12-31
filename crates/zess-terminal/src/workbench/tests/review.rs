use super::*;
use fixtures::{Terminal, item, single_selection};
use zess_plugin::{
    PluginOutput,
    review::{ReviewDraft, ReviewDraftTarget, ReviewQuote, ReviewSource},
};
use zess_ui::Display;

#[test]
fn a_review_draft_blocks_plugin_language_edits_to_the_file_underneath() {
    let mut terminal = Terminal::document("first\nlast");
    terminal.state.workspace_root = "/project".into();
    let file = &mut terminal.state.buffers[0];
    file.kind = BufferKind::Text {
        path: Some("/project/main.rs".into()),
    };
    file.language.format = true;
    file.language.code_action = true;
    terminal.render();
    assert!(terminal.workbench.format_source(&terminal.state).is_some());
    assert!(
        terminal
            .workbench
            .code_action_target(&terminal.state)
            .is_some()
    );

    terminal.native("comment");
    for command in [
        zess_protocol::FORMAT_COMMAND,
        zess_protocol::CODE_ACTION_COMMAND,
    ] {
        let action = HostRequest::Action {
            name: command.into(),
            argument: Value::Null,
        };
        assert!(
            terminal
                .workbench
                .apply_request(action, &terminal.state)
                .is_err()
        );
    }
}

#[test]
fn restoring_a_review_keeps_the_original_quote_and_the_reply_being_edited() {
    let mut terminal = Terminal::document("first\nlast");
    terminal.state.workspace_root = "/project".into();
    terminal.state.buffers[0].kind = BufferKind::Text {
        path: Some("/project/main.rs".into()),
    };
    terminal.native("comment");
    terminal
        .workbench
        .paste("line one\nline two", &terminal.state)
        .unwrap();
    terminal.native("write");

    let comment = ReviewDraft {
        target: ReviewDraftTarget::New(ReviewQuote {
            source: ReviewSource::Document {
                path: "main.rs".into(),
            },
            start_line: 1,
            end_line: 1,
            code: "first\n".into(),
        }),
        body: "line one\nline two".into(),
    };
    assert!(
        terminal
            .workbench
            .native("exit", Value::Null, &terminal.state, &mut Vec::new())
            .is_err()
    );
    terminal.native("review-send");
    terminal.workbench.review_submitted(1);
    terminal.workbench.pages.open("review", json!({}));
    let subscription = terminal.workbench.pages.subscription().unwrap();
    let inbox = |id| PluginOutput {
        display: Some(Display {
            rows: vec![item("C1"), item("C2")],
            ..Default::default()
        }),
        selection: Some(single_selection(id)),
        ..Default::default()
    };
    terminal.publish(subscription, 0, inbox("C1"));
    terminal.native("review.reply");
    terminal
        .workbench
        .paste("yes\nand", &terminal.state)
        .unwrap();
    terminal.publish(subscription, 0, inbox("C2"));

    let saved = terminal.workbench.workspace_view(&terminal.state);
    assert_eq!(saved.review_drafts, std::slice::from_ref(&comment));
    let mut restored = Workbench::default();
    restored.restore(&saved, &terminal.state).unwrap();
    restored
        .native("write-quit", Value::Null, &terminal.state, &mut Vec::new())
        .unwrap();
    let reply = ReviewDraft {
        target: ReviewDraftTarget::Reply("C1".parse().unwrap()),
        body: "yes\nand".into(),
    };
    let mut effects = Vec::new();
    restored
        .native("review-send", Value::Null, &terminal.state, &mut effects)
        .unwrap();
    let [Effect::Command(CommandAction::PublishReview { drafts })] = effects.as_slice() else {
        panic!("the publication should include both drafts");
    };
    assert_eq!(drafts, &[comment, reply]);
    restored.review_submitted(drafts.len());
    restored.review_result(false);
    assert_eq!(
        &restored.workspace_view(&terminal.state).review_drafts,
        drafts
    );

    terminal.native("write");
    terminal.workbench.review_result(true);
    assert_eq!(
        terminal
            .workbench
            .workspace_view(&terminal.state)
            .review_drafts,
        drafts[1..]
    );
    terminal.native("review.reply");
    terminal.native("quit!");
    let cancelled = terminal.workbench.workspace_view(&terminal.state);
    assert!(cancelled.draft.is_none());
    assert_eq!(cancelled.review_drafts, drafts[1..]);
}

#[test]
fn a_review_jump_selects_whole_lines_only_in_the_verified_document_version() {
    let mut terminal = Terminal::document("é\n猫\r\nlast");
    terminal.workbench.pages.open("review", json!({}));
    let subscription = terminal.workbench.pages.subscription().unwrap();
    terminal.publish(
        subscription,
        0,
        PluginOutput {
            display: Some(Display {
                rows: vec![item("C3")],
                ..Default::default()
            }),
            selection: Some(single_selection("C3")),
            ..Default::default()
        },
    );
    let w = &mut terminal.workbench;
    for version in [0, 1] {
        let mut effects = Vec::new();
        w.native("review.jump", Value::Null, &terminal.state, &mut effects)
            .unwrap();
        let Some(Effect::DocumentJump {
            source,
            action: CommandAction::OpenReviewSource { thread },
        }) = effects.pop()
        else {
            panic!("the active review should determine the jump");
        };
        assert_eq!(thread, "C3".parse().unwrap());
        let result = CommandOutcome::ReviewSourceOpened {
            buffer_id: 7,
            version,
            start_line: 2,
            end_line: 3,
        };
        let jump = w.complete_document_jump(source, &result, &terminal.state);
        if version == 0 {
            assert!(jump.is_err());
            assert_eq!(w.pages.primary_item(), Some("C3"));
            assert!(matches!(w.active_surface(), PaneSurface::Page));
        } else {
            jump.unwrap();
            assert!(matches!(
                w.active_surface(),
                PaneSurface::Document { buffer_id: 7 }
            ));
            let position = w.documents.view_state(7, 1).unwrap();
            assert_eq!(
                position.ranges,
                [zess_protocol::TextRange { anchor: 2, head: 9 }]
            );
        }
    }
}

#[test]
fn only_the_current_page_selection_can_start_a_source_jump() {
    let mut terminal = Terminal::document("first\nlast");
    let subscription_id = terminal.open_files(vec![item("A"), item("B")], vec![]);
    terminal.native("data.move-down");
    let current = terminal.last_update(subscription_id).1.generation;
    let lines = zess_plugin::SelectedLines {
        source: zess_plugin::SourceRevision::Head {
            path: "note".into(),
        },
        start_line: 2,
        end_line: 2,
        code: "original".into(),
    };
    for generation in [0, current] {
        let effects = terminal
            .workbench
            .apply_resource(
                ResourceUpdate {
                    subscription_id,
                    generation,
                    kind: ResourceUpdateKind::Page,
                    cache: Default::default(),
                    document: None,
                    document_scoped: false,
                    metadata: None,
                    output: PluginOutput {
                        requests: vec![HostRequest::OpenSource(lines.clone())],
                        ..Default::default()
                    },
                },
                &terminal.state,
            )
            .unwrap();
        if generation == current {
            assert!(matches!(effects.as_slice(), [Effect::DocumentJump {
                action: CommandAction::Request {
                    request: HostRequest::OpenSource(selected),
                    target: CommandTarget::Page { subscription_id: id, .. },
                }, ..
            }] if *id == subscription_id && *selected == lines));
        } else {
            assert!(effects.is_empty());
        }
    }
}
