use super::*;

#[test]
fn git_repository_keys_and_hints_are_local_to_the_sidebar_and_project_diff() {
    use zess_plugin::{BindingCommand, command_menu::binding_entries};

    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let mut catalog = session.binding_catalog();
    let keymap = catalog.bind_keymap(&session.identities);
    let prefix = ["space".into(), "g".into()];
    for (scope, kind) in [
        ("git-sidebar", Some("git-sidebar")),
        ("git-project-diff", None),
        ("git-history", Some("git-history")),
        ("git-commit-files", Some("git-commit-files")),
    ] {
        let scopes = ["global", scope];
        let context = CommandContext {
            scopes: &scopes.map(|name| session.identities.intern_scope(name)),
            buffer_kind: kind,
            ..Default::default()
        };
        for mode in ["normal", "select"] {
            let hints = binding_entries(
                &catalog.commands,
                keymap.effective_bindings(&scopes, mode),
                context,
                &prefix,
            );
            let historical = matches!(scope, "git-history" | "git-commit-files");
            if !historical {
                assert!(matches!(
                    keymap.resolve(&scopes, mode, &["space".into(), "g".into(), "h".into()]),
                    KeyResolution::Command("git.sidebar.history")
                ));
            }
            for (key, label, argument) in [
                ("c", "Commit", "commit"),
                ("A", "Amend last commit", "commit --amend"),
                ("f", "Fetch", "fetch"),
                ("p", "Pull", "pull"),
                ("P", "Push", "push"),
            ] {
                let keys = ["space".into(), "g".into(), key.into()];
                let binding = keymap.resolve(&scopes, mode, &keys);
                if historical {
                    assert!(matches!(binding, KeyResolution::Unbound));
                    continue;
                }
                assert!(
                    hints.contains(&(key.into(), label.into())),
                    "{scope} {mode} {key}"
                );
                let KeyResolution::Command(command) = binding else {
                    panic!("expected a Git command for {scope} {mode} {key}");
                };
                assert!(matches!(
                    catalog.implementation(command),
                    Some(BindingCommand::Request(HostRequest::Action { name, argument: payload }))
                        if name == "git" && *payload == json!({"argument": argument})
                ));
            }
        }
    }
}

#[test]
fn the_published_git_catalog_completes_only_options_for_the_current_argument() {
    use zess_plugin::command_menu::{CompletionDirection, complete_command};
    use zess_protocol::ServerMessage;

    let fixture = Fixture::new();
    let session = fixture.session(&[]);
    let message = serde_json::to_vec(&ServerMessage::Bindings(session.binding_catalog())).unwrap();
    let ServerMessage::Bindings(bindings) = serde_json::from_slice(&message).unwrap() else {
        panic!("expected the binding catalog");
    };

    for (prefix, expected) in [
        ("git co", "git commit"),
        ("git commit --a", "git commit --amend"),
        ("git commit  --amend  --n", "git commit  --amend  --no-edit"),
        ("git commit --no-edit ", "git commit --no-edit --amend"),
        ("git commit --amend --a", "git commit --amend --a"),
        ("git fetch --", "git fetch --all"),
        ("git pull --", "git pull --ff-only"),
        ("git push -", "git push -u"),
        ("git push --s", "git push --set-upstream"),
        ("git push origin --", "git push origin --"),
    ] {
        let mut text = prefix.to_owned();
        complete_command(
            &bindings.commands,
            CommandContext::default(),
            &mut text,
            &mut None,
            CompletionDirection::Next,
            80,
        );
        assert_eq!(text, expected);
    }
}
