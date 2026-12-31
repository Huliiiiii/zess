use std::time::Duration;

use serde_json::{Value, json};
use zess_plugin::{
    BufferPlugin, CliHandler, ItemSelection, ItemSelectionSource, PluginContext, PluginInput,
    PreviewContent, Registry,
};

use super::*;

const ADD: &str = r#"{
    "source":{"kind":"worktree","path":"src/a.rs"},
    "start_line":5, "end_line":6, "code":"one\r\ntwo",
    "body":"Check both lines", "model":"alpha", "role":"reviewer"
}"#;

fn cli(review: &Rc<RefCell<Review>>) -> CliHandler {
    let mut registry = Registry::<()>::default();
    register(&mut registry, review);
    registry.cli_handler("review").unwrap()
}

#[test]
fn reloading_the_registry_keeps_the_quote_and_each_authors_identity() {
    let review = Rc::default();
    let call = cli(&review);
    assert_eq!(call(&["add".into()], Some(ADD)).unwrap()["id"], "C1");
    review
        .borrow_mut()
        .publish(vec![ReviewDraft {
            target: ReviewDraftTarget::Reply("C1".parse().unwrap()),
            body: "Which line?".into(),
        }])
        .unwrap();

    let call = cli(&review);
    call(
        &["reply".into(), "C1".into()],
        Some(r#"{"body":"Second","model":"beta","role":"author"}"#),
    )
    .unwrap();
    let thread = call(&["show".into(), "C1".into()], None).unwrap();
    assert_eq!(
        thread,
        json!({
            "id":"C1",
            "quote": {
                "source":{"kind":"worktree","path":"src/a.rs"},
                "start_line":5, "end_line":6, "code":"one\r\ntwo"
            },
            "messages":[
                {"sequence":1,"author":"agent","model":"alpha","role":"reviewer","body":"Check both lines"},
                {"sequence":2,"author":"user","body":"Which line?"},
                {"sequence":3,"author":"agent","model":"beta","role":"author","body":"Second"}
            ],
            "next":null
        })
    );
    assert_eq!(review.borrow().unread_count(), 1);
}

#[test]
fn invalid_agent_payloads_leave_the_inbox_unchanged() {
    let review = Rc::default();
    let call = cli(&review);
    for (field, value) in [
        ("source", json!({"kind":"index","path":"../outside"})),
        ("source", json!({"kind":"worktree","path":"src/"})),
        ("source", json!({"kind":"worktree","path":"src/."})),
        ("source", json!({"kind":"head","path":"a","commit":"extra"})),
        ("source", json!({"kind":"worktree","path":"C:\\outside"})),
        (
            "source",
            json!({"kind":"commit","path":"a","commit":"main"}),
        ),
        ("start_line", json!(0)),
        ("end_line", json!(7)),
        ("author", json!("user")),
        ("role", json!("   ")),
        ("code", json!(format!("{}\nb", "a".repeat(65536)))),
    ] {
        let mut input: Value = serde_json::from_str(ADD).unwrap();
        input[field] = value;
        assert!(
            call(&["add".into()], Some(&input.to_string())).is_err(),
            "{field}"
        );
    }
    assert_eq!(review.borrow().unread_count(), 0);
    call(&["add".into()], Some(ADD)).unwrap();
    assert!(call(&["reply".into(), "C1".into()], Some(ADD)).is_err());
    let list = call(&["list".into()], None).unwrap();
    assert_eq!(list["threads"].as_array().unwrap().len(), 1);
    assert_eq!(list["threads"][0]["messages"], 1);
}

#[test]
fn a_missing_reply_target_rejects_the_entire_batch() {
    let mut review = Review::default();
    let draft = ReviewDraft {
        target: ReviewDraftTarget::New(ReviewQuote {
            source: zess_plugin::review::ReviewSource::Document { path: "a".into() },
            start_line: 1,
            end_line: 1,
            code: "test".into(),
        }),
        body: "First".into(),
    };
    let reply = ReviewDraft {
        target: ReviewDraftTarget::Reply("C1".parse().unwrap()),
        body: "Second".into(),
    };
    assert!(review.publish(vec![draft, reply]).is_err());
    assert!(
        review.call(&["list".into()], None).unwrap()["threads"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn opening_an_older_projection_leaves_newer_replies_unread() {
    let review = Rc::default();
    let call = cli(&review);
    call(&["add".into()], Some(ADD)).unwrap();
    call(&["add".into()], Some(ADD)).unwrap();
    let mut input = PluginInput {
        buffer_id: 1,
        view_id: 1,
        generation: 1,
        preview_debounce: Duration::ZERO,
        preview_area: None,
        event: "select".into(),
        argument: Value::Null,
        query_changes: None,
        resource_argument: None,
        query: None,
        options: Value::Null,
        mode: ModeId::NORMAL,
        selection: ItemSelection {
            primary: Some("C2".into()),
            ..ItemSelection::default()
        },
        view_selection: None,
        item_selection_source: ItemSelectionSource::View,
        register: None,
        context: PluginContext::default(),
    };
    let first = review
        .borrow_mut()
        .update(&input, &mut crate::TestHost)
        .unwrap();
    call(
        &["reply".into(), "C2".into()],
        Some(r#"{"body":"New reply","model":"beta","role":"writer"}"#),
    )
    .unwrap();
    input.event = "open".into();
    input.item_selection_source = ItemSelectionSource::PageCommand(first.item_source_revision);
    let latest = review
        .borrow_mut()
        .update(&input, &mut crate::TestHost)
        .unwrap();
    assert_eq!(review.borrow().unread_count(), 2);
    assert_eq!(latest.selection.unwrap().primary.as_deref(), Some("C2"));
    let [
        HostRequest::Preview {
            content: PreviewContent::Rows { rows, .. },
            focus: false,
            ..
        },
    ] = latest.requests.as_slice()
    else {
        panic!("expected an inline discussion preview");
    };
    assert_eq!(
        rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        [
            "Worktree  src/a.rs:5–6",
            "5 │ one",
            "6 │ two",
            "",
            "Agent · alpha · reviewer (self-reported)",
            "Check both lines",
            "",
            "Agent · beta · writer (self-reported)",
            "New reply",
        ]
    );

    input.item_selection_source = ItemSelectionSource::PageCommand(latest.item_source_revision);
    review
        .borrow_mut()
        .update(&input, &mut crate::TestHost)
        .unwrap();
    let list = call(&["list".into()], None).unwrap();
    assert_eq!(list["threads"][0]["unread"], true);
    assert_eq!(list["threads"][1]["unread"], false);
}

#[test]
fn long_discussions_continue_at_the_first_omitted_message() {
    let review = Rc::default();
    let call = cli(&review);
    call(&["add".into()], Some(ADD)).unwrap();
    let body = "a".repeat(65536);
    let input = json!({"model":"alpha","role":"reviewer","body":body}).to_string();
    for _ in 0..9 {
        call(&["reply".into(), "C1".into()], Some(&input)).unwrap();
    }
    let first = call(&["show".into(), "C1".into()], None).unwrap();
    let next = first["next"].as_u64().unwrap();
    let second = call(&["show".into(), "C1".into(), next.to_string()], None).unwrap();
    assert!(second["next"].is_null());
    let pages = [first, second];
    for page in &pages {
        assert!(serde_json::to_vec(page).unwrap().len() < 1024 * 1024);
    }
    let messages = pages
        .iter()
        .flat_map(|page| page["messages"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 10);
    for (index, message) in messages.iter().enumerate().skip(1) {
        assert_eq!(message["sequence"], index + 1);
        assert_eq!(message["body"], body);
    }
}
