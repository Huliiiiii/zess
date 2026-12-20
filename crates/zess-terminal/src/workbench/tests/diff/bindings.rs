use super::*;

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
