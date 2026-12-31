use std::collections::VecDeque;

use super::*;

mod diff;
mod files_cache;
mod fixtures;
mod inlay_hints;
mod pointer;
mod rendering;
mod review;
mod stack;

pub(super) fn confirmation_registry(confirm: &str) -> zess_plugin::Registry<()> {
    use zess_plugin::{CommandImplementation, CommandScope, PluginRegistrar, Registry};

    let mut registry = Registry::default();
    for name in ["prompt.submit", "prompt.cancel"] {
        registry.register_action(
            name,
            name,
            CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    registry.binding("global", "prompt", &["Enter"], "prompt.submit");
    registry.binding("confirmation", "prompt", &[confirm], "prompt.submit");
    registry.binding("confirmation", "prompt", &["Esc"], "prompt.cancel");
    registry
}

#[test]
fn a_counted_jump_back_leaves_forward_jumps_one_step_apart() {
    let mut terminal = fixtures::Terminal::document("one\ntwo\nthree\nfour");
    terminal.bindings(&[
        ("text", "normal", &["g", "e"], "goto-file-end"),
        ("text", "normal", &["g", "g"], "goto-file-start"),
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
        ("global", "normal", &["Tab"], "jump-forward"),
    ]);
    for (keys, line) in [
        (&["g", "e"][..], 3),
        (&["2", "g", "g"], 1),
        (&["2", "C-o"], 0),
        (&["C-i"], 3),
        (&["Tab"], 1),
    ] {
        for key in keys {
            terminal.key(key);
        }
        assert_eq!(
            terminal
                .workbench
                .documents
                .position(7, terminal.active_view()),
            Some((line, 0)),
            "{keys:?}"
        );
    }
}

#[test]
fn search_jumps_restore_the_selection_before_preview_and_each_repeat() {
    let mut terminal = fixtures::Terminal::document("red bat blue blue");
    terminal.bindings(&[
        ("text", "normal", &["/"], "search-forward"),
        ("global", "prompt", &["Enter"], "prompt.submit"),
        ("global", "prompt", &["Esc"], "prompt.cancel"),
    ]);
    terminal.native("move-right");
    terminal.key("/");
    terminal.key("b");
    assert_eq!(terminal.selection(), (4, 4));
    terminal.key("l");
    terminal.key("Enter");
    assert_eq!(terminal.selection(), (8, 9));
    terminal.native("search-next");
    assert_eq!(terminal.selection(), (13, 14));
    terminal.native("search-previous");
    assert_eq!(terminal.selection(), (8, 9));

    for key in ["/", "r", "Esc", "/", "z", "Enter"] {
        terminal.key(key);
    }
    for expected in [(13, 14), (8, 9), (1, 1)] {
        terminal.native("jump-backward");
        assert_eq!(terminal.selection(), expected);
    }
    terminal.native("move-right");
    terminal.native("jump-backward");
    assert_eq!(terminal.selection(), (2, 2));
}

#[test]
fn jumping_back_from_a_diagnostic_restores_the_word_jump_selection() {
    let mut terminal = fixtures::Terminal::document("alpha beta gamma");
    terminal.state.buffers[0].diagnostics = Some(zess_protocol::DocumentDiagnostics {
        version: 1,
        ranges: vec![0..3, 11..16],
    });
    terminal.render();
    terminal.native("goto-word");
    terminal.key("a");
    terminal.key("a");
    assert_eq!(terminal.selection(), (6, 9));
    terminal.native("goto-next-diagnostic");
    assert_eq!(terminal.selection(), (11, 15));
    terminal.native("goto-next-diagnostic");
    terminal.native("move-left");

    terminal.native("jump-backward");
    assert_eq!(terminal.selection(), (6, 9));
    terminal.native("jump-backward");
    assert_eq!(terminal.selection(), (0, 0));
}

#[test]
fn git_arguments_are_forwarded_to_the_session_even_when_the_subcommand_is_missing() {
    use zess_plugin::{CommandImplementation, CommandScope, PluginRegistrar, Registry};

    let mut registry = Registry::<()>::default();
    for (mode, key, name) in [
        ("normal", ":", "command-prompt"),
        ("prompt", "Enter", "prompt.submit"),
    ] {
        registry.register_action(
            name,
            name,
            CommandScope::Workspace,
            CommandImplementation::Native,
        );
        registry.binding("global", mode, &[key], name);
    }
    registry.register_command(
        "git",
        "Run a Git subcommand",
        CommandScope::Workspace,
        CommandImplementation::Native,
    );
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    workbench.set_catalog(registry.binding_catalog());
    let state = SessionSnapshot {
        buffers: vec![zess_protocol::BufferSummary {
            id: 7,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            lsp: zess_protocol::LanguageServerCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };

    for (input, expected) in [
        (":git", ""),
        (":git push -u origin main", "push -u origin main"),
    ] {
        for key in input.chars() {
            workbench.key(&key.to_string(), &state, 80).unwrap();
        }
        let effects = workbench.key("Enter", &state, 80).unwrap();
        assert!(effects.iter().any(|effect| matches!(effect,
            Effect::Command(CommandAction::Request {
                request: HostRequest::Action { name, argument },
                ..
            }) if name == "git" && argument["argument"] == expected
        )));
        assert!(workbench.git.is_none());
    }
}

#[test]
fn workspace_search_from_git_history_sends_the_submitted_pattern_to_the_server() {
    use zess_plugin::{CommandImplementation, Registry};
    use zess_protocol::{ClientMessage, resource::ResourceRequest};

    let mut bindings = Registry::<()>::default();
    for (scope, mode, keys, command) in [
        (
            "global",
            "normal",
            vec!["space", "/"],
            "workspace.search.open",
        ),
        ("global", "prompt", vec!["Enter"], "prompt.submit"),
        ("minibuffer", "prompt", vec!["Left"], "prompt.move-left"),
    ] {
        bindings.register_action(
            command,
            command,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
        bindings.keymap.map(
            scope,
            mode,
            keys.into_iter().map(str::to_owned).collect(),
            Some(command.into()),
        );
    }
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    workbench.set_catalog(bindings.binding_catalog());
    workbench.pages.open("git-history", json!({}));
    workbench.pages.take_requests();

    for key in ["space", "/", "^", "$", "Left", "x", "Enter"] {
        workbench.key(key, &state, 80).unwrap();
    }

    assert!(workbench.pages.take_requests().into_iter().any(|message| {
        matches!(message, ClientMessage::Resource {
            request: ResourceRequest::ResolveResults {
                locations: zess_protocol::resource::ResultLocations::Search { pattern, start: None }, ..
            },
        } if pattern == "^x$")
    }));
}

#[test]
fn queued_navigation_keeps_following_keys_in_order_while_the_editor_is_covered() {
    use crate::{ReceivedInput, client_commands::DeferredInput};
    let mut terminal = fixtures::Terminal::document("origin");
    let mut summary = terminal.state.buffers[0].clone();
    summary.id = 8;
    terminal.state.buffers.push(summary);
    let events = VecDeque::from([ReceivedInput::Paste("after jump".into())]);
    assert!(
        terminal
            .workbench
            .open_file_layer(8, &terminal.state, events)
    );
    terminal.native("jump-backward");
    assert_eq!(terminal.workbench.active_pane().unwrap().buffer_id, 7);
    assert!(terminal.workbench.has_pending_file_input());
    assert!(
        matches!(terminal.workbench.next_file_input(),Some(DeferredInput::Event(ReceivedInput::Paste(body))) if body=="after jump")
    );
    assert!(!terminal.workbench.has_pending_file_input());
}

#[test]
fn draft_navigation_preserves_the_unsent_input() {
    let mut terminal = fixtures::Terminal::document("source");
    terminal.bindings(&[
        ("global", "prompt", &["Esc"], "prompt.cancel"),
        ("global", "normal", &["C-o"], "jump-backward"),
        ("global", "normal", &["C-i"], "jump-forward"),
    ]);
    let subscription = terminal.open_files(vec![fixtures::item("source")], vec![]);
    terminal
        .workbench
        .open_layer("commit".into(), "edit me", false)
        .unwrap();
    terminal.native("escape");
    let before = terminal.workbench.workspace_view(&terminal.state).draft;
    assert!(terminal.key("C-o").is_empty());
    fixtures::cell(&terminal.render(), "source");
    terminal.workbench.plugin_prompt(
        "rename".into(),
        String::new(),
        zess_plugin::MiniBufferMode::Text,
        None,
        None,
    );
    assert!(terminal.key("Esc").iter().any(|event|matches!(
        event, Effect::Command(CommandAction::PagePrompt{subscription_id,cancelled:true,..})if *subscription_id==subscription)));
    terminal.workbench.page_prompt_result(
        subscription,
        "rename",
        &zess_protocol::CommandOutcome::Applied,
    );
    assert!(!terminal.workbench.editor.prompt_active());
    assert_eq!(
        terminal.workbench.workspace_view(&terminal.state).draft,
        before
    );
    terminal.key("C-i");
    fixtures::cell(&terminal.render(), "edit me");
    assert_eq!(
        terminal.workbench.workspace_view(&terminal.state).draft,
        before
    );
}

#[test]
fn client_restart_allows_an_unsaved_fullscreen_page_only_with_a_restorable_view() {
    let mut terminal = fixtures::Terminal::document("underlying");
    terminal.state.buffers.push(zess_protocol::BufferSummary {
        id: 8,
        modified: true,
        ..terminal.state.buffers[0].clone()
    });
    let pane = DocumentPane {
        view_id: 1,
        buffer_id: 8,
    };
    let document = zess_protocol::document::DocumentSnapshot {
        buffer_id: 8,
        version: 2,
        modified: true,
        readonly: false,
        path: Some("private.txt".into()),
        language: None,
        history: zess_protocol::document::DocumentHistory::default(),
        text: "unsaved".into(),
    };
    terminal
        .workbench
        .show_fullscreen(DocumentEditor::Page(pane));
    terminal
        .workbench
        .apply_document(DocumentEvent::Snapshot(document.clone()), &terminal.state)
        .unwrap();
    terminal.native("move-right");

    let state = &terminal.state;
    let workbench = &terminal.workbench;
    let saved = workbench.workspace_view(state);
    assert!(workbench.leave_notice(state).is_some());
    assert!(
        workbench
            .restart_client_notice(state, Some(&saved))
            .is_none()
    );
    assert!(
        workbench
            .restart_client_notice(state, Some(&WorkspaceView::default()))
            .is_some()
    );

    let mut resumed = Workbench::default();
    resumed.restore(&saved, state).unwrap();
    resumed
        .apply_document(DocumentEvent::Snapshot(document.clone()), state)
        .unwrap();
    assert_eq!(resumed.active_pane(), Some(pane));
    assert_eq!(resumed.documents.position(8, 1), Some((0, 1)));
    resumed
        .native("jump-backward", Value::Null, state, &mut vec![])
        .unwrap();
    assert_eq!(resumed.active_pane().unwrap().buffer_id, 7);
    let covered = resumed.workspace_view(state);
    let mut restored = Workbench::default();
    restored.restore(&covered, state).unwrap();
    assert_eq!(restored.active_pane().unwrap().buffer_id, 7);
    restored
        .native("jump-forward", Value::Null, state, &mut vec![])
        .unwrap();
    assert_eq!(restored.active_pane(), Some(pane));
    restored
        .apply_document(DocumentEvent::Snapshot(document.clone()), state)
        .unwrap();
    assert_eq!(restored.documents.position(8, 1), Some((0, 1)));
    let mut stale = saved.clone();
    stale.page_document.as_mut().unwrap().layer_id += 1;
    assert!(
        workbench
            .restart_client_notice(state, Some(&stale))
            .is_some()
    );
    let mut incomplete = saved;
    incomplete.page_document_position = None;
    assert!(
        workbench
            .restart_client_notice(state, Some(&incomplete))
            .is_some()
    );

    let mut temporary = Workbench::default();
    temporary.synchronize(state);
    assert!(temporary.open_file_layer(8, state, VecDeque::new()));
    temporary
        .apply_document(DocumentEvent::Snapshot(document), state)
        .unwrap();
    temporary.documents.text_for_view(pane).unwrap();
    assert!(
        temporary
            .restart_client_notice(state, Some(&temporary.workspace_view(state)))
            .is_some()
    );
}

#[test]
fn restoring_a_closed_document_layer_returns_to_its_page() {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Workbench::default()
    };
    workbench.pages.open("git-history", json!({}));
    workbench.show_fullscreen(DocumentEditor::Page(DocumentPane {
        buffer_id: 8,
        view_id: 1,
    }));
    let state = SessionSnapshot {
        buffers: vec![zess_protocol::BufferSummary {
            id: 7,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            lsp: zess_protocol::LanguageServerCapabilities::default(),
            diagnostics: None,
        }],
        ..Default::default()
    };
    let saved = workbench.workspace_view(&state);
    let mut reattached = Workbench::default();

    reattached.restore(&saved, &state).unwrap();

    assert_eq!(
        reattached.active_pane(),
        Some(DocumentPane {
            view_id: 1,
            buffer_id: 7,
        })
    );
    assert_eq!(reattached.pages.scope(), Some("git-history"));
    assert!(reattached.workspace_view(&state).page_document.is_none());
}

#[test]
fn reconnecting_returns_to_the_previous_document_when_an_unsaved_file_layer_joins_the_workspace() {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Default::default()
    };
    let mut state = SessionSnapshot {
        buffers: vec![
            zess_protocol::BufferSummary {
                id: 7,
                kind: BufferKind::Text { path: None },
                modified: false,
                deleted: false,
                lsp: zess_protocol::LanguageServerCapabilities::default(),
                diagnostics: None,
            },
            zess_protocol::BufferSummary {
                id: 8,
                kind: BufferKind::Text {
                    path: Some(".git/COMMIT_EDITMSG".into()),
                },
                modified: true,
                deleted: false,
                lsp: zess_protocol::LanguageServerCapabilities::default(),
                diagnostics: None,
            },
        ],
        ..Default::default()
    };
    let previous = workbench.active_pane();
    assert!(workbench.open_file_layer(8, &state, VecDeque::new()));
    workbench.synchronize(&state);
    let saved = workbench.workspace_view(&state);
    assert_eq!(workbench.active_document(&state).unwrap().buffer_id, 8);

    state.client_actions.push(zess_protocol::ClientAction {
        id: 9,
        kind: ClientActionKind::Open { buffer_id: 8 },
    });
    workbench.synchronize(&state);
    assert_eq!(workbench.active_document(&state), previous);
    assert!(workbench.workspace_view(&state).page_document.is_none());

    state.client_actions.clear();
    state.workspace.buffers.push(8);
    let mut reattached = Workbench::default();
    reattached.restore(&saved, &state).unwrap();
    assert_eq!(reattached.active_document(&state), previous);
    assert!(reattached.workspace_view(&state).page_document.is_none());
}

#[test]
fn restoring_the_workspace_view_adopts_its_draft() {
    let state = SessionSnapshot::default();
    let mut workbench = Workbench::default();
    workbench.open_layer("commit".into(), "old", false).unwrap();
    let mut saved = workbench.workspace_view(&state);
    saved.draft.as_mut().unwrap().text = "new".into();
    saved.layer_watermark += 1;
    saved.stacks.get_mut(&0).unwrap().insert(
        0,
        zess_protocol::workspace_view::Layer {
            id: saved.layer_watermark,
            temporary: false,
            content: zess_protocol::workspace_view::LayerContent::Draft { source: None },
        },
    );

    workbench.restore(&saved, &state).unwrap();
    assert_eq!(workbench.active_draft().unwrap().text.text(), "new");
    assert_eq!(workbench.workspace_view(&state).stacks[&0].len(), 1);
    assert_eq!(workbench.workspace_view(&state).draft, saved.draft);

    saved.draft = None;
    workbench.restore(&saved, &state).unwrap();
    assert!(workbench.workspace_view(&state).draft.is_none());
}
