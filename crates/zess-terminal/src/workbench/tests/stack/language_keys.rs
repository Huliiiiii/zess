use super::*;
use zess_protocol::{CODE_ACTION_COMMAND, CODE_ACTION_KEY_SCOPE};

#[test]
fn switching_documents_with_the_same_bindings_cancels_the_pending_code_action() {
    let (mut workbench, mut state) = documents(&[7, 8]);
    for buffer in &mut state.buffers {
        buffer.language.code_action = true;
    }
    let mut registry = Registry::<()>::default();
    for (scope, keys, command) in [
        (
            CODE_ACTION_KEY_SCOPE,
            &["space", "a"][..],
            CODE_ACTION_COMMAND,
        ),
        ("text", &["a"], "command-prompt"),
    ] {
        registry.register_action(
            command,
            command,
            CommandScope::focused(&[scope]),
            CommandImplementation::Native,
        );
        registry.binding(scope, "normal", keys, command);
    }
    workbench.set_catalog(registry.binding_catalog());

    workbench.key("space", &state, 80).unwrap();
    workbench.document_opened(1, 7, &state);
    assert_eq!(workbench.active_pane().unwrap().buffer_id, 7);
    assert!(workbench.key("a", &state, 80).unwrap().is_empty());
    assert!(!workbench.editor.prompt_active());

    workbench.key("space", &state, 80).unwrap();
    assert!(
        matches!(workbench.key("a", &state, 80).unwrap().as_slice(), [Effect::CodeActions(query)] if query.source.pane.buffer_id == 7)
    );
}

#[test]
fn a_binding_uncovered_by_a_capability_change_requires_a_new_prefix() {
    let mut terminal = fixtures::Terminal::document("x");
    terminal.bindings(&[
        ("text", "normal", &["space", "a"], "command-prompt"),
        (
            CODE_ACTION_KEY_SCOPE,
            "normal",
            &["space", "a"],
            CODE_ACTION_COMMAND,
        ),
    ]);
    terminal.state.buffers[0].language.code_action = true;
    terminal.key("space");
    terminal.state.buffers[0].language.code_action = false;
    assert!(terminal.key("a").is_empty());
    assert!(!terminal.workbench.editor.prompt_active());

    terminal.key("space");
    terminal.key("a");
    assert!(terminal.workbench.editor.prompt_active());
}
