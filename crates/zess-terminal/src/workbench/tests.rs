use super::*;

mod diff;
mod files_cache;
mod fixtures;
mod pointer;
mod rendering;
mod stack;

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
            definition_supported: false,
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
            request: ResourceRequest::Subscribe { source, .. },
        } if source.kind.as_str() == "workspace-search" && source.argument == json!({"pattern":"^x$"}))
    }));
}

#[test]
fn restoring_a_closed_document_layer_returns_to_its_page() {
    let mut workbench = Workbench {
        panes: Some(DocumentPanes::new(1, 7)),
        ..Workbench::default()
    };
    workbench.pages.open("git-history", json!({}));
    workbench.show_fullscreen(Fullscreen::Page(DocumentPane {
        buffer_id: 8,
        view_id: 1,
    }));
    let state = SessionSnapshot {
        buffers: vec![zess_protocol::BufferSummary {
            id: 7,
            kind: BufferKind::Text { path: None },
            modified: false,
            deleted: false,
            definition_supported: false,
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
                definition_supported: false,
                diagnostics: None,
            },
            zess_protocol::BufferSummary {
                id: 8,
                kind: BufferKind::Text {
                    path: Some(".git/COMMIT_EDITMSG".into()),
                },
                modified: true,
                deleted: false,
                definition_supported: false,
                diagnostics: None,
            },
        ],
        ..Default::default()
    };
    let previous = workbench.active_pane();
    assert!(workbench.open_file_layer(8, &state));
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

    workbench.restore(&saved, &state).unwrap();
    assert_eq!(workbench.workspace_view(&state).draft, saved.draft);

    saved.draft = None;
    workbench.restore(&saved, &state).unwrap();
    assert!(workbench.workspace_view(&state).draft.is_none());
}
