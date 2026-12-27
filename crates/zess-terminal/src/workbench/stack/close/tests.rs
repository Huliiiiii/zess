use super::*;
use zess_protocol::BufferSummary;

fn split() -> (Workbench, SessionSnapshot) {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut state = SessionSnapshot::default();
    state.workspace.current = Some(7);
    for id in [7, 8] {
        state.workspace.buffers.push(id);
        state.buffers.push(BufferSummary {
            id,
            kind: BufferKind::Text {
                path: Some(format!("{id}.rs")),
            },
            modified: true,
            deleted: false,
            lsp: zess_protocol::LanguageServerCapabilities::default(),
            diagnostics: None,
        });
    }
    workbench.split_pane(Axis::Vertical, &state).unwrap();
    (workbench, state)
}

#[test]
fn closing_a_pane_removes_its_overlay_and_keeps_the_shared_modified_document() {
    let (mut workbench, state) = split();
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    let split = workbench.workspace_view(&state);
    workbench.close_active_pane(&state).unwrap();

    let remaining = workbench.workspace_view(&state);
    assert_eq!(
        remaining.text_panes.as_ref().unwrap().panes(),
        [DocumentPane {
            view_id: 1,
            buffer_id: 7
        }]
    );
    assert_eq!(
        remaining.stacks,
        BTreeMap::from([(1, split.stacks[&1].clone())])
    );
    assert!(workbench.close_active_pane(&state).is_err());
    assert_eq!(workbench.workspace_view(&state), remaining);

    workbench
        .native("stack.undo", Value::Null, &state, &mut Vec::new())
        .unwrap();
    let restored = workbench.workspace_view(&state);
    assert_eq!(
        restored.text_panes.unwrap().panes(),
        split.text_panes.unwrap().panes()
    );
    assert_eq!(restored.stacks, split.stacks);
}

#[test]
fn undoing_a_pane_close_restores_the_inactive_history_tab_and_its_selected_file() {
    let (mut workbench, state) = split();
    workbench.pages.open("git-history", json!({}));
    workbench
        .pages
        .open("git-commit-files", json!({"commit": "abc"}));
    let mut history = workbench.pages.snapshot();
    let files = history.stack.last_mut().unwrap();
    files.selection = zess_plugin::ItemSelection {
        primary: Some("file:second.rs".into()),
        anchor: Some("file:second.rs".into()),
        selected: vec!["file:second.rs".into()],
    };
    files.scroll = 1;
    workbench.pages.restore(history.clone());

    let switch = |current: &str, source: &str, tab_kind: &str, target: &str, kind: &str| {
        HostRequest::Navigate {
            navigation: Navigation::Page {
                group: "review".into(),
                current: current.into(),
                page: target.into(),
                kind: kind.into(),
                argument: json!({}),
                source: Some(zess_plugin::PageNavigationSource {
                    kind: source.into(),
                    tab_kind: tab_kind.into(),
                }),
            },
        }
    };
    let files = switch(
        "history",
        "git-commit-files",
        "git-history",
        "files",
        "files",
    );
    assert!(workbench.pages.request(&files, 1));
    workbench.sync_stack_pages().unwrap();
    workbench.close_active_pane(&state).unwrap();
    workbench
        .native("stack.undo", Value::Null, &state, &mut Vec::new())
        .unwrap();

    assert_eq!(workbench.pages.scope(), Some("files"));
    let back = switch("files", "files", "files", "history", "git-history");
    assert!(workbench.pages.request(&back, 1));
    assert_eq!(workbench.pages.stack_positions(), history.stack);
}

#[test]
fn a_pending_file_edit_keeps_its_pane_open() {
    let (mut workbench, state) = split();
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    let action = CommandAction::PagePrompt {
        subscription_id: workbench.pages.subscription().unwrap(),
        input: Default::default(),
        purpose: "create".into(),
        confirmation: None,
        text: "new.rs".into(),
        cancelled: false,
    };
    let _pending = workbench.pages.track_file_edit(&action, None).unwrap();
    let before = workbench.workspace_view(&state);

    assert!(workbench.close_active_pane(&state).is_err());
    assert_eq!(workbench.workspace_view(&state), before);
}

#[test]
fn closing_other_panes_checks_covered_documents_before_removing_any_pane() {
    let (mut workbench, state) = split();
    let middle = workbench.active_pane().unwrap();
    workbench.split_pane(Axis::Horizontal, &state).unwrap();
    let keep = workbench.active_pane().unwrap();
    workbench.focus_pane(middle.view_id);
    workbench.document_opened(middle.view_id, 8, &state);
    workbench.pages.open("files", Value::Null);
    workbench.sync_stack_pages().unwrap();
    workbench.focus_pane(keep.view_id);
    let before = workbench.workspace_view(&state);

    assert!(workbench.close_other_panes(&state).is_err());
    assert_eq!(workbench.workspace_view(&state), before);

    workbench.document_opened(keep.view_id, 8, &state);
    let retained = workbench.active_pane().unwrap();
    workbench.close_other_panes(&state).unwrap();
    assert_eq!(workbench.panes.as_ref().unwrap().panes(), [retained]);
    assert_eq!(workbench.stack_documents(), BTreeSet::from([7, 8]));
}
