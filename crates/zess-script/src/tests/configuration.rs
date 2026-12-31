use super::*;

#[test]
fn configuration_merges_only_declared_fields_for_each_target() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load_builtin_plugins().unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"define mouse "not an option name"
define kinds : list "git" "git-commit-files"
let
  : editor #f
  configure
    editor
      mouse editor
    which-key
      enabled #f
configure
  which-key
    expand-groups #t
  editor
    theme "zed-one-dark"
    scroll-lines : + 2 3
    preview-debounce-ms 0
  ,kinds
    stats-alignment : string-append "con" "secutive"
  git
    gutter #f
  git-sidebar
    statusline ""
"#,
        ))
        .unwrap();
    let editor = runtime.editor_options();
    assert!(!editor.mouse);
    let catalog = runtime.configuration().bindings;
    assert!(!catalog.which_key.enabled);
    assert!(catalog.which_key.expand_groups);
    let help = &catalog.status.view_options["help"];
    assert_eq!(help["key-groups"]["space g"], "Git");
    assert_eq!(editor.scroll_lines, 5);
    assert_eq!(editor.preview_debounce, Duration::ZERO);
    assert_eq!(runtime.configured_theme().as_deref(), Some("zed-one-dark"));
    assert_eq!(
        runtime.view_options("git"),
        serde_json::json!({
            "sidebar-side": "left", "split-direction": "right",
            "stats-alignment": "consecutive", "gutter": false
        })
    );
    assert_eq!(
        runtime.view_options("git-commit-files"),
        serde_json::json!({"stats-alignment": "consecutive"})
    );
    assert_eq!(
        runtime.view_options("git-sidebar"),
        serde_json::json!({"statusline": ""})
    );
}

#[test]
fn view_fields_are_applied_in_order_including_nested_objects() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"configure
  review
    details : options (obsolete #t)
  review
    details #f
    details : obj "title" "before" "width" 30
    details : options (title "after")
    data : options (inner (options (width 30)))
    data : options (inner #f) (inner (options (title "after")))
"#,
        ))
        .unwrap();
    assert_eq!(
        runtime.view_options("review"),
        serde_json::json!({
            "details": {"title":"after", "width":30},
            "data": {"inner":{"width":30, "title":"after"}}
        })
    );
}

#[test]
fn labels_and_formats_keep_the_last_value_for_each_name() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"configure
  mode-labels
    insert "INSERT"
  status-formats
    items "{selected}/{items}"
  mode-labels
    normal "FIRST"
    normal "NORMAL"
  status-formats
    pending "FIRST:{count}"
    pending "待处理 {count}"
"#,
        ))
        .unwrap();
    let mut context = zess_plugin::StatusContext {
        width: 80,
        mode: Some("normal".into()),
        active: true,
        plugin_status_data: serde_json::json!({"files": {"pending_count": 2}}),
        ..Default::default()
    };
    let line = runtime.format_statusline("default", &context).unwrap();
    assert_eq!(line.left[0].text, " NORMAL ");
    assert_eq!(line.right[0].text, "待处理 2 · 0/0");
    context.mode = Some("insert".into());
    assert_eq!(
        runtime.format_statusline("default", &context).unwrap().left[0].text,
        " INSERT "
    );
}

#[test]
fn invalid_updates_leave_mode_labels_and_status_formats_unchanged() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            "configure\n  mode-labels\n    normal \"NORMAL\"\n  status-formats\n    pending \"P:{count}\"\n",
        ))
        .unwrap();
    for update in [
        "configure\n  mode-labels\n    normal \"changed\"\n    insert 42",
        "configure\n  mode-labels\n    normal \"changed\"\n    insert",
        "configure\n  status-formats\n    pending \"changed\"\n    items \"{unknown}\"",
        "configure\n  status-formats\n    pending \"changed\"\n    items",
    ] {
        assert!(
            runtime.load(&directory.write("invalid.w", update)).is_err(),
            "{update}"
        );
        let line = runtime
            .format_statusline(
                "default",
                &zess_plugin::StatusContext {
                    active: true,
                    width: 80,
                    mode: Some("normal".into()),
                    plugin_status_data: serde_json::json!({"files": {"pending_count": 2}}),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(line.left[0].text, " NORMAL ");
        assert_eq!(line.right[0].text, "P:2 · 0 selected / 0 items");
    }
}

#[test]
fn confirmation_belongs_to_the_registered_action_id_across_handler_changes() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let publish = zess_plugin::ConfirmableAction {
        id: "review.publish",
        default_confirm: true,
    };
    runtime.register_native_command(publish.id, "Publish", zess_plugin::CommandScope::Workspace);
    runtime.register_confirmation(publish);
    runtime.register_command_alias("send", publish.id);
    let alias = directory.write("alias.w", "configure\n  action send\n    confirm #f\n");
    assert!(runtime.load(&alias).is_err());
    assert!(runtime.requires_confirmation(publish));

    runtime
        .load(&directory.write(
            "config.w",
            r#"configure
  action review.publish
    confirm #f
register-action "review.publish" 'workspace "Publish review"
  lambda : argument
    . argument
"#,
        ))
        .unwrap();
    assert!(!runtime.requires_confirmation(publish));
}

#[test]
fn invalid_configuration_sections_are_rejected() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    for section in [
        "action",
        "action git.push",
        "action unknown\n    confirm #f",
        "keys global\n    \"x\" \"help\"",
        "keys (global text)",
        "keys global normal\n    (\"x\" ()) \"help\"",
        "keys global normal\n    (\"x\" (\"h\" \"h\")) \"help\"",
        "keys global normal\n    (\"x\" ((\"a\" \"b\") \"c\")) \"help\"",
        "keys global normal\n    \"x\" \"help\" (hide-in-which-key 1)",
        "keys global normal\n    \"x\" \"help\" (hide-in-help #t)",
        "which-key\n    enabled \"off\"",
        "which-key\n    expand-group #t",
        "theme zed-one-dark diff.added",
        "statusline files",
    ] {
        let path = directory.write("incomplete.w", &format!("configure\n  {section}\n"));
        assert!(runtime.load(&path).is_err(), "{section}");
    }
}
