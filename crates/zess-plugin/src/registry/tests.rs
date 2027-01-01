use super::*;

#[test]
fn confirmation_rejects_unreachable_keys_and_unsupported_actions() {
    for (keys, command, argument) in [
        (vec!["g", "g"], Some("prompt.submit"), None),
        (vec!["C-Enter"], Some("prompt.submit"), None),
        (vec!["y"], Some("prompt.submit"), Some("yes")),
        (vec!["y"], Some("prompt.clear"), None),
        (vec!["Esc"], None, None),
    ] {
        let mut registry = Registry::<()>::default();
        for action in ["prompt.submit", "prompt.cancel", "prompt.clear"] {
            registry.register_action(
                action,
                action,
                crate::CommandScope::focused(&["global"]),
                CommandImplementation::Native,
            );
        }
        for (key, action) in [("Enter", "prompt.submit"), ("Esc", "prompt.cancel")] {
            registry.keymap.map(
                "confirmation",
                "prompt",
                vec![key.into()],
                Some(action.into()),
            );
        }
        registry.keymap.map_with_argument(
            "confirmation",
            "prompt",
            keys.iter().map(ToString::to_string).collect(),
            command.map(str::to_owned),
            argument.map(str::to_owned),
        );
        assert!(registry.validate_bindings().is_err(), "{keys:?}");
    }
}

#[test]
fn status_formats_report_unknown_names_fields_and_wrong_types() {
    let registry = Registry::<()>::default();
    for (formats, expected) in [
        (serde_json::json!(false), "status-formats must be an object"),
        (
            serde_json::json!({"unknown": ""}),
            "unknown status format unknown",
        ),
        (
            serde_json::json!({"pending": 2}),
            "status format pending must be a string",
        ),
        (
            serde_json::json!({"pending": "{items}"}),
            "unknown field {items} in status format pending",
        ),
        (
            serde_json::json!({"pending": "{count"}),
            "unmatched brace in status format pending",
        ),
        (
            serde_json::json!({"pending": "count}"}),
            "unmatched brace in status format pending",
        ),
    ] {
        assert_eq!(
            registry
                .validate_view_options_value(None, &serde_json::json!({"status-formats": formats}))
                .unwrap_err()
                .to_string(),
            expected
        );
    }
    for formats in [
        serde_json::json!({"pending": "待处理 {count}", "items": "{items}/{selected}", "loading": ""}),
        serde_json::Value::Object(
            crate::DEFAULT_STATUS_FORMATS
                .iter()
                .map(|(name, template)| ((*name).into(), serde_json::json!(template)))
                .collect(),
        ),
    ] {
        registry
            .validate_view_options_value(None, &serde_json::json!({"status-formats": formats}))
            .unwrap();
    }
}

#[test]
fn default_yank_register_requires_one_writable_character() {
    let registry = Registry::<()>::default();
    for register in ["+", "*", "\"", "a", "_"] {
        registry
            .validate_view_options_value(
                None,
                &serde_json::json!({
                    "default-yank-register": register,
                }),
            )
            .unwrap();
    }
    for register in [
        serde_json::json!(""),
        serde_json::json!("ab"),
        serde_json::json!(true),
        serde_json::json!("#"),
    ] {
        assert!(
            registry
                .validate_view_options_value(
                    None,
                    &serde_json::json!({
                        "default-yank-register": register,
                    })
                )
                .is_err()
        );
    }
}

#[test]
fn invalid_layout_options_are_rejected_at_startup_and_on_view_updates() {
    for (kind, options) in [
        ("text", serde_json::json!({"soft-wrap": "false"})),
        ("text", serde_json::json!({"inlay-hints": "true"})),
        ("text", serde_json::json!({"line-number": "relative"})),
        (
            "text",
            serde_json::json!({"line-number": {"select": "other"}}),
        ),
        ("text", serde_json::json!({"line-number": {"normal": true}})),
        ("diff", serde_json::json!({"filler-char": false})),
        ("diff", serde_json::json!({"filler-char": ""})),
        ("diff", serde_json::json!({"filler-char": "ab"})),
        ("diff", serde_json::json!({"filler-char": "界"})),
        ("diff", serde_json::json!({"filler-char": "\u{301}"})),
        ("diff", serde_json::json!({"filler-char": "\n"})),
        ("stack-manager", serde_json::json!({"placement": "above"})),
        ("git", serde_json::json!({"sidebar-side": "current"})),
        ("git", serde_json::json!({"split-direction": 1})),
    ] {
        let mut registry = Registry::<()>::default();
        assert!(
            registry
                .validate_view_options_value(Some(kind), &options)
                .is_err()
        );
        registry.update_view_options(kind, options.as_object().unwrap().clone());
        assert!(registry.validate_view_options().is_err());
    }
}

#[test]
fn wrap_indicator_accepts_printable_text_and_rejects_control_characters() {
    let registry = Registry::<()>::default();
    for indicator in ["", "↪ ", "↪→", "e\u{301}"] {
        registry
            .validate_view_options_value(
                Some("text"),
                &serde_json::json!({"wrap-indicator": indicator}),
            )
            .unwrap();
    }
    for indicator in ["line\nbreak", "tab\there", "\u{1b}[31m"] {
        assert!(
            registry
                .validate_view_options_value(
                    Some("text"),
                    &serde_json::json!({"wrap-indicator": indicator}),
                )
                .is_err()
        );
    }
    assert!(
        registry
            .validate_view_options_value(
                Some("text"),
                &serde_json::json!({"wrap-indicator": true}),
            )
            .is_err()
    );
}

#[test]
fn text_wrap_indicator_follows_soft_wrap_and_uses_the_configured_value() {
    assert_eq!(
        crate::text_wrap_indicator("text", None),
        Some(crate::DEFAULT_WRAP_INDICATOR)
    );
    assert_eq!(
        crate::text_wrap_indicator(
            "text",
            Some(&serde_json::json!({
                "wrap-indicator": "↪  ",
            }))
        ),
        Some("↪  ")
    );
    assert_eq!(
        crate::text_wrap_indicator(
            "text",
            Some(&serde_json::json!({
                "wrap-indicator": "",
            }))
        ),
        Some("")
    );
    assert_eq!(
        crate::text_wrap_indicator("text", Some(&serde_json::json!({"soft-wrap": false}))),
        None
    );
    assert_eq!(crate::text_wrap_indicator("help", None), None);
}

#[test]
fn binding_validation_follows_the_native_command_behind_an_alias() {
    for (id, argument) in [
        ("delete", "before"),
        ("stack.move-to", "0"),
        ("stack.force-remove", "all"),
    ] {
        let mut registry = Registry::default();
        let scope = crate::CommandScope::focused(&["stack-manager"]);
        registry.register_command(id, id, scope.clone(), CommandImplementation::Native);
        registry.register_command_alias("custom", id);
        registry.keymap.map_with_argument(
            "stack-manager",
            "normal",
            vec!["x".into()],
            Some("custom".into()),
            Some(argument.into()),
        );
        assert!(registry.validate_bindings().is_err());

        registry.register_command(id, id, scope, CommandImplementation::External(()));
        registry.validate_bindings().unwrap();
    }
}

#[test]
fn aliases_follow_command_replacement_and_reassignment() {
    let mut registry = Registry::default();
    registry.register_command_alias("open", "files");
    registry.register_command(
        "files",
        "Files",
        crate::CommandScope::Workspace,
        CommandImplementation::External(1),
    );
    registry.register_command(
        "files",
        "Updated files",
        crate::CommandScope::Workspace,
        CommandImplementation::External(2),
    );
    let info = registry.catalog().resolve("open").unwrap();
    assert_eq!(info.id, "files");
    assert_eq!(info.description, "Updated files");
    assert_eq!(info.command_line.as_ref().unwrap().aliases, ["open"]);
    assert!(matches!(
        registry.lookup_command("open"),
        Ok(("files", CommandImplementation::External(2)))
    ));

    registry.register_command(
        "search",
        "Search",
        crate::CommandScope::Workspace,
        CommandImplementation::External(3),
    );
    registry.register_command_alias("open", "search");
    registry.register_command_alias("open", "search");
    assert!(
        registry
            .catalog()
            .resolve("files")
            .unwrap()
            .command_line
            .as_ref()
            .unwrap()
            .aliases
            .is_empty()
    );
    assert_eq!(
        registry
            .catalog()
            .resolve("search")
            .unwrap()
            .command_line
            .as_ref()
            .unwrap()
            .aliases,
        ["open"]
    );
    assert!(matches!(
        registry.lookup_command("open"),
        Ok(("search", CommandImplementation::External(3)))
    ));
}

#[test]
fn session_requests_cross_the_binding_protocol_by_command_name() {
    let mut registry = Registry::<()>::default();
    let request = HostRequest::Session(crate::SessionRequest::ReleaseDraft {
        namespace: "notes".into(),
        key: "reply".into(),
        id: 7,
        version: 3,
    });
    registry.register_command(
        "notes@release",
        "Release draft",
        crate::CommandScope::Workspace,
        CommandImplementation::Request(request.clone()),
    );

    let encoded = serde_json::to_vec(&registry.binding_catalog()).unwrap();
    let catalog: BindingCatalog = serde_json::from_slice(&encoded).unwrap();
    assert!(matches!(
        catalog.implementation("notes@release"),
        Some(BindingCommand::Script)
    ));
    let (_, CommandImplementation::Request(action)) =
        registry.lookup_command("notes@release").unwrap()
    else {
        panic!("the session must retain the registered draft operation");
    };
    assert_eq!(action, &request);
}

#[test]
fn internal_actions_have_no_command_line_entry() {
    let mut registry = Registry::default();
    registry.register_action(
        "move",
        "Move selection",
        crate::CommandScope::Workspace,
        CommandImplementation::External(1),
    );
    registry.register_command_alias("step", "move");
    assert!(registry.catalog().resolve_command_line("move").is_none());
    assert!(registry.catalog().resolve_command_line("step").is_none());
    assert_eq!(registry.catalog().command_line_entries().count(), 0);
    assert!(matches!(
        registry.lookup_command("step"),
        Ok(("move", CommandImplementation::External(1)))
    ));
}

#[test]
fn command_line_names_and_aliases_share_one_action() {
    let mut registry = Registry::default();
    registry.register_action(
        "file.save",
        "Save file",
        crate::CommandScope::Workspace,
        CommandImplementation::External(1),
    );
    registry.register_command_line("file.save", "write");
    registry.register_command_alias("w", "write");
    let entries = registry
        .catalog()
        .command_line_entries()
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 1);
    let (action, entry) = entries[0];
    assert_eq!(action.id, "file.save");
    assert_eq!(entry.name, "write");
    assert_eq!(entry.aliases, ["w"]);
    for name in ["write", "w"] {
        assert_eq!(
            registry.catalog().resolve_command_line(name).unwrap().id,
            "file.save"
        );
    }
    assert!(
        registry
            .catalog()
            .resolve_command_line("file.save")
            .is_none()
    );
    assert!(matches!(
        registry.lookup_command("w"),
        Ok(("file.save", CommandImplementation::External(1)))
    ));
}

#[test]
fn command_line_aliases_do_not_replace_action_ids() {
    let mut registry = Registry::default();
    registry.register_action(
        "test",
        "Internal action",
        crate::CommandScope::Workspace,
        CommandImplementation::External(1),
    );
    registry.register_command(
        "check",
        "Public command",
        crate::CommandScope::Workspace,
        CommandImplementation::External(2),
    );
    registry.register_command_alias("test", "check");
    registry.register_command_alias("verify", "check");

    assert_eq!(registry.catalog().resolve("test").unwrap().id, "test");
    assert!(matches!(
        registry.lookup_command("test"),
        Ok(("test", CommandImplementation::External(1)))
    ));
    let command = registry.catalog().resolve_command_line("test").unwrap();
    assert_eq!(command.id, "check");
    assert!(matches!(
        registry.lookup_command(&command.id),
        Ok(("check", CommandImplementation::External(2)))
    ));
    assert!(matches!(
        registry.lookup_command("verify"),
        Ok(("check", CommandImplementation::External(2)))
    ));
}
