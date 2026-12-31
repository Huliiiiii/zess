use super::*;

#[test]
fn invalid_confirmation_reload_preserves_the_configured_keys_and_hints() {
    use zess_plugin::{ConfirmationAction, ConfirmationKeys};

    let fixture = Fixture::new();
    let config = fixture.write("init.w", "");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
    let bindings = |session: &Session| {
        let mut catalog = session.binding_catalog();
        let keymap = catalog.bind_keymap(&session.identities);
        ConfirmationKeys::resolve(&keymap, &catalog.commands).unwrap()
    };
    let defaults = bindings(&session);
    assert_eq!(
        defaults.choices(),
        [("[Enter]".into(), "Confirm"), ("[Esc]".into(), "Cancel")]
    );
    assert_eq!(defaults.action("y"), None);

    fs::write(
        &config,
        r#"configure
  aliases
    accept "prompt.submit"
  keys confirmation prompt
    "Enter" #f
    "y" "accept"
    "space" "prompt.submit"
    "n" #f
    "A-space" "prompt.cancel"
"#,
    )
    .unwrap();
    session.command("config-reload").unwrap();
    let check_keys = |keys: ConfirmationKeys| {
        assert_eq!(
            keys.choices(),
            [
                ("[space]/[y]".into(), "Confirm"),
                ("[A-space]/[Esc]".into(), "Cancel")
            ]
        );
        assert_eq!(keys.action("Enter"), None);
        assert_eq!(keys.action("n"), None);
        assert_eq!(keys.action("y"), Some(ConfirmationAction::Confirm));
        assert_eq!(keys.action(" "), Some(ConfirmationAction::Confirm));
        assert_eq!(keys.action("A- "), Some(ConfirmationAction::Cancel));
        assert_eq!(keys.action("Esc"), Some(ConfirmationAction::Cancel));
    };
    check_keys(bindings(&session));

    fs::write(
        &config,
        "configure\n  keys confirmation prompt\n    \"Enter\" #f\n",
    )
    .unwrap();
    assert!(session.command("config-reload").is_err());
    check_keys(bindings(&session));
}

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
            if scope == "git-sidebar" {
                for (key, command) in [
                    ("H", "preview.move-left"),
                    ("J", "preview.move-down"),
                    ("K", "preview.move-up"),
                    ("L", "preview.move-right"),
                ] {
                    assert!(matches!(
                        keymap.resolve(&scopes, mode, &[key.into()]),
                        KeyResolution::Command(actual) if actual == command
                    ));
                }
            }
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
                ("X", "Amend without editing", "commit --amend --no-edit"),
                ("f", "Fetch", "fetch"),
                ("p", "Pull", "pull"),
                ("P", "Push", "push"),
            ] {
                let keys = ["space".into(), "g".into(), key.into()];
                let binding = keymap.resolve(&scopes, mode, &keys);
                let direct = keymap.resolve(&scopes, mode, &[key.into()]);
                if historical {
                    assert!(matches!(binding, KeyResolution::Unbound));
                    assert!(matches!(direct, KeyResolution::Unbound));
                    continue;
                }
                assert!(
                    hints.contains(&(key.into(), label.into())),
                    "{scope} {mode} {key}"
                );
                let KeyResolution::Command(command) = binding else {
                    panic!("expected a Git command for {scope} {mode} {key}");
                };
                if scope == "git-sidebar" {
                    assert!(matches!(direct, KeyResolution::Command(id) if id == command));
                } else {
                    assert!(matches!(direct, KeyResolution::Unbound));
                }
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
