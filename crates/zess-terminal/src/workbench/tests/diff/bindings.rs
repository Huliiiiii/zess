use super::*;

#[test]
fn a_repository_key_still_runs_when_the_last_changed_file_disappears_during_the_prefix() {
    let mut terminal = fixtures::Terminal::document("");
    let workbench = &mut terminal.workbench;
    let state = &terminal.state;
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "git.fetch",
        "Fetch",
        zess_plugin::CommandScope::focused(&["git-sidebar", "git-project-diff"]),
        CommandImplementation::Request(HostRequest::Action {
            name: "git".into(),
            argument: json!({"argument": "fetch"}),
        }),
    );
    for scope in ["git-sidebar", "git-project-diff"] {
        registry.binding(scope, "normal", &["space", "g", "f"], "git.fetch");
    }
    workbench.set_catalog(registry.binding_catalog());
    let (subscription, generation) = open_git_sidebar(workbench, state);
    let publish = |workbench: &mut Workbench, files: &[&str]| {
        publish_sidebar(
            workbench,
            state,
            subscription,
            generation,
            DiffSide::Unstaged,
            files,
        );
    };
    publish(workbench, &["file"]);
    for key in ["space", "g"] {
        workbench.key(key, state, 100).unwrap();
    }
    publish(workbench, &[]);

    let fetch = |workbench: &mut Workbench| {
        let effects = workbench.key("f", state, 100).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Command(CommandAction::Request {
                request: HostRequest::Action { name, argument },
                ..
            }) if name == "git" && argument["argument"] == "fetch"
        )));
    };
    fetch(workbench);
    command(workbench, state, "git.sidebar.focus-editor");
    assert!(workbench.active_git_project());
    for key in ["space", "g"] {
        workbench.key(key, state, 100).unwrap();
    }
    fetch(workbench);
}

#[test]
fn remapped_git_operations_follow_the_effective_prefix() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    registry.buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        "git-sidebar",
        "stage",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "G", "s"],
        "git.sidebar.stage",
    );
    registry.register_action(
        "custom.action",
        "Custom action",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::External(()),
    );
    registry.binding("global", "normal", &["C-g", "x"], "custom.action");
    workbench.set_catalog(registry.binding_catalog());

    let has_label = |workbench: &mut Workbench, text: &str| {
        workbench
            .render(&state, 100, 12)
            .unwrap()
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.text.contains(text))
    };
    workbench.key("C-g", &state, 100).unwrap();
    assert!(has_label(&mut workbench, "Custom action"));
    assert!(!has_label(&mut workbench, "Git operations"));
    workbench.key("Esc", &state, 100).unwrap();

    for key in ["space", "G"] {
        workbench.key(key, &state, 100).unwrap();
    }
    assert!(has_label(&mut workbench, "Git operations"));
    assert!(has_label(&mut workbench, "Stage selected files"));
    let effects = workbench.key("s", &state, 100).unwrap();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Command(CommandAction::Invoke {
            target: CommandTarget::Page { input, .. },
            name,
            ..
        }) if name == "git.sidebar.stage" && input.selection.primary.as_deref() == Some("file:alpha.txt")
    )));
}

#[test]
fn changing_focus_during_a_git_prefix_consumes_the_next_key() {
    let (mut workbench, state) = open_project_diff_for(&["alpha.txt"]);
    let mut registry = Registry::<()>::default();
    registry.register_action(
        "command-prompt",
        "Open command prompt",
        zess_plugin::CommandScope::Workspace,
        CommandImplementation::Native,
    );
    registry.binding("global", "normal", &["a"], "command-prompt");
    registry.buffer_command(
        "git.sidebar.stage",
        "Stage selected files",
        "git-sidebar",
        "stage",
    );
    registry.binding(
        "git-sidebar-unstaged",
        "normal",
        &["space", "g", "a"],
        "git.sidebar.stage",
    );
    workbench.set_catalog(registry.binding_catalog());

    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    workbench.focus_git_sidebar(false);
    workbench.key("a", &state, 100).unwrap();
    assert!(!workbench.editor.prompt_active());
    workbench.key("a", &state, 100).unwrap();
    assert!(workbench.editor.prompt_active());
}

#[test]
fn a_project_binding_survives_a_hunk_change_during_the_prefix() {
    let (mut workbench, state) = show_folded_project_diff();
    let mut registry = Registry::<()>::default();
    for (name, label) in [
        ("command-prompt", "Page action"),
        ("git.diff.stage-hunk", "Hunk action"),
    ] {
        registry.register_action(
            name,
            label,
            zess_plugin::CommandScope::Workspace,
            CommandImplementation::Native,
        );
    }
    let keys = ["space", "g", "a"];
    registry.binding("git-project-diff", "normal", &keys, "command-prompt");
    registry.binding("git-hunk-unstaged", "normal", &keys, "git.diff.stage-hunk");
    registry.binding(
        "git-hunk-unstaged",
        "normal",
        &["space", "g", "r"],
        "git.diff.stage-hunk",
    );
    workbench.set_catalog(registry.binding_catalog());

    let hints = |workbench: &mut Workbench| {
        workbench
            .render(&state, 100, 12)
            .unwrap()
            .rows
            .into_iter()
            .flat_map(|row| row.spans)
            .map(|span| span.text)
            .collect::<String>()
    };
    for key in ["space", "g"] {
        workbench.key(key, &state, 100).unwrap();
    }
    let before = hints(&mut workbench);
    assert!(before.contains("Page action"));
    assert!(before.contains("Hunk action"));
    for _ in 0..2 {
        command(&mut workbench, &state, "move-down");
    }
    assert!(workbench.git_cursor_hunk(&state).is_none());
    let after = hints(&mut workbench);
    assert!(after.contains("Page action"));
    assert!(!after.contains("Hunk action"));
    workbench.key("a", &state, 100).unwrap();
    assert!(workbench.editor.prompt_active());
}
