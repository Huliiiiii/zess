use super::*;
use zess_plugin::{StatusContent, StatusContext};

#[test]
fn mode_labels_fit_whole_graphemes_and_stay_blank_for_views_without_a_mode() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            "configure\n  mode-labels\n    normal \"👩‍💻界\"\n",
        ))
        .unwrap();
    let config = runtime.configuration().bindings.status;
    for (width, active, mode, expected) in [
        (6, true, Some("normal"), " 👩‍💻界 "),
        (6, false, Some("normal"), " 👩‍💻界 "),
        (4, false, Some("normal"), "👩‍💻界"),
        (3, false, Some("normal"), "👩‍💻"),
        (1, true, Some("normal"), ""),
        (6, false, None, "      "),
    ] {
        let context = StatusContext {
            mode: mode.map(String::from),
            width,
            active,
            ..Default::default()
        };
        let local = config.format_local("default", &context).unwrap();
        let script = runtime.format_statusline("default", &context).unwrap();
        for line in [local, script] {
            assert_eq!(line.left[0].text, expected);
            if !active {
                assert_eq!(line.left[0].style, "status.inactive");
            }
        }
    }
}

#[test]
fn default_statusline_shows_file_deletion_independently_of_unsaved_changes() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let config = runtime.configuration().bindings.status;
    for (modified, deleted, expected) in [
        (false, true, " NOR  main.rs [deleted]"),
        (true, true, " NOR  main.rs [+] [deleted]"),
        (true, false, " NOR  main.rs [+]"),
    ] {
        let context = StatusContext {
            title: "main.rs".into(),
            mode: Some("normal".into()),
            active: true,
            width: 80,
            modified,
            content: StatusContent::text((0, 0), 1, deleted),
            ..Default::default()
        };
        let local = config.format_local("default", &context).unwrap();
        let script = runtime.format_statusline("default", &context).unwrap();
        for line in [local, script] {
            let text = line
                .left
                .into_iter()
                .map(|span| span.text)
                .collect::<String>();
            assert_eq!(text, expected);
        }
    }
}

#[test]
fn a_grapheme_split_across_status_spans_leaves_room_for_the_right_region() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"require "zess/status"
register-statusline "custom"
  lambda : context
    statusline (list (status-span "👩‍" "left") (status-span "💻" "right")) "" "OK"
"#,
        ))
        .unwrap();
    let line = runtime
        .format_statusline("custom", &StatusContext::default())
        .unwrap();
    let row = line.render(4, 0, true);
    assert_eq!(
        row.iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "👩‍💻OK"
    );
}

#[test]
fn history_status_omits_zero_counts_in_both_renderers() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let config = runtime.configuration().bindings.status;
    for (ahead, behind, expected) in [(0, 0, ""), (2, 0, "↑2 "), (0, 3, "↓3 "), (2, 3, "↑2 ↓3 ")]
    {
        let context = StatusContext {
            kind: "git-history".into(),
            plugin_status_data: serde_json::json!({"git": {"ahead": ahead, "behind": behind}}),
            content: StatusContent::Items {
                selection_count: 1,
                item_count: 4,
                primary: None,
            },
            ..Default::default()
        };
        let local = config.format_local("default", &context).unwrap();
        let script = runtime.format_statusline("default", &context).unwrap();
        for line in [local, script] {
            assert_eq!(
                line.right
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>(),
                format!("{expected}1 selected / 4 items")
            );
        }
    }
}

#[test]
fn git_sidebar_status_keeps_the_title_separate_from_totals_at_narrow_widths() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let config = runtime.configuration().bindings.status;
    let context = StatusContext {
        kind: "git-sidebar".into(),
        title: "Git".into(),
        mode: Some("normal".into()),
        active: true,
        width: 34,
        plugin_status: serde_json::json!({
            "git": {"state": "ready", "additions": 9124, "deletions": 1401, "unknown_files": 1}
        }),
        ..Default::default()
    };
    let local = config.format_local("default", &context).unwrap();
    let script = runtime.format_statusline("default", &context).unwrap();
    for line in [local, script] {
        let text = line
            .render(context.width, context.right_inset, context.active)
            .into_iter()
            .map(|span| span.text)
            .collect::<String>();
        assert!(text.starts_with(" NOR  Git +9124  -1401"));
    }
}

#[test]
fn binding_catalog_exports_status_configuration_for_client_rendering() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"require "zess/status"
configure
  mode-labels
    normal "N"
  status-formats
    pending "Waiting {count}"
  preview
    statusline "preview"
    gutter #f
  statusline files
    left '(mode " " title)
    right '((join " · " pending (join "/" items custom)))
register-statusline-component 'custom
  lambda : context
    . "custom"
"#,
        ))
        .unwrap();
    let catalog = runtime.configuration().bindings;
    let status = serde_json::to_value(catalog.status).unwrap();
    assert_eq!(status["mode_labels"]["normal"], "N");
    assert_eq!(status["status_formats"]["pending"], "Waiting {count}");
    assert_eq!(status["view_options"]["preview"]["gutter"], false);
    assert_eq!(
        status["layouts"]["files"]["left"],
        serde_json::json!([
            {"Component": "mode"}, {"Literal": " "}, {"Component": "title"}
        ])
    );
    assert_eq!(
        status["layouts"]["files"]["right"],
        serde_json::json!([
            {"Join": {"separator": " · ", "elements": [
                {"Component": "pending"},
                {"Join": {"separator": "/", "elements": [{"Component": "items"}, {"Component": "custom"}]}}
            ]}}
        ])
    );
    assert!(
        status["builtin_statuslines"]
            .as_array()
            .unwrap()
            .contains(&Value::String("default".into()))
    );
    assert!(
        status["builtin_components"]
            .as_array()
            .unwrap()
            .contains(&Value::String("title".into()))
    );
    assert!(
        !status["builtin_components"]
            .as_array()
            .unwrap()
            .contains(&Value::String("custom".into()))
    );
    let revision = runtime.binding_revision();
    runtime
        .load(&directory.write(
            "labels.w",
            "configure\n  mode-labels\n    normal \"NORMAL\"\n",
        ))
        .unwrap();
    assert!(runtime.binding_revision() > revision);
    assert_eq!(
        runtime.configuration().bindings.status.mode_labels["normal"],
        "NORMAL"
    );
}

#[test]
fn plugins_can_register_components_and_declare_layouts_from_their_own_module() {
    let directory = SourceDirectory::new();
    directory.write(
        "plugin.w",
        r#"provide install
require "zess/config"
require "zess/status"
define : install
  configure
    statusline plugin-buffer
      center '(plugin-part)
  register-statusline-component 'plugin-part
    lambda : context
      status-span (get context 'title "") "plugin.role"
"#,
    );
    let config = directory.write("config.w", "require \"plugin\"\ninstall\n");
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.preload_modules(&directory.0).unwrap();
    runtime.load(&config).unwrap();
    runtime.validate_statusline_layouts().unwrap();
    runtime.engine.run("(#%gc-collect)").unwrap();
    let line = runtime
        .format_statusline(
            "default",
            &StatusContext {
                kind: "plugin-buffer".into(),
                title: "dynamic title".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(line.center[0].text, "dynamic title");
    assert_eq!(line.center[0].style, "plugin.role");
}

#[test]
fn source_positions_use_the_old_line_when_the_new_line_is_absent() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load_builtin_plugins().unwrap();
    runtime
        .load(&directory.write(
            "left.w",
            r#"require "zess/status"
register-statusline-component 'custom
  lambda : context
    . "Configured left"
configure
  statusline diff
    left '(custom)
"#,
        ))
        .unwrap();
    let context = StatusContext {
        kind: "diff".into(),
        content: StatusContent::Diff {
            old_line: Some(42),
            new_line: None,
            selection_count: 1,
        },
        ..Default::default()
    };
    let line = runtime.format_statusline("diff", &context).unwrap();
    assert_eq!(line.left[0].text, "Configured left");
    assert_eq!(
        line.right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "42"
    );

    runtime
        .load(&directory.write(
            "right.w",
            "configure\n  statusline diff\n    right '(source-position)\n",
        ))
        .unwrap();
    let line = runtime.format_statusline("default", &context).unwrap();
    assert_eq!(line.right[0].text, "42");
}

#[test]
fn layouts_keep_order_styles_and_only_join_nonempty_components() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"require "zess/status"
configure
  statusline files
    right '((join " · " pending items custom))
    left '(mode " " title modified loading)
register-statusline-component 'custom
  lambda : context
    status-span (get context 'title "") "plugin.custom"
"#,
        ))
        .unwrap();
    runtime.validate_statusline_layouts().unwrap();
    let mut context = StatusContext {
        kind: "files".into(),
        active: true,
        width: 80,
        mode: Some("normal".into()),
        title: "Files".into(),
        content: StatusContent::Items {
            selection_count: 1,
            primary: None,
            item_count: 4,
        },
        plugin_status_data: serde_json::json!({"files": {"pending_count": 2}}),
        ..Default::default()
    };
    let line = runtime.format_statusline("default", &context).unwrap();
    assert!(line.center.iter().all(|span| span.text.is_empty()));
    assert_eq!(
        line.left
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        " NOR  Files"
    );
    assert_eq!(
        line.right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "2 pending · 1 selected / 4 items · Files"
    );
    assert_eq!(line.right.last().unwrap().style, "plugin.custom");
    assert_eq!(line.left[0].style, "status.normal");
    context.title.clear();
    context.plugin_status_data = serde_json::json!({"files": {"pending_count": 0}});
    let line = runtime.format_statusline("default", &context).unwrap();
    assert_eq!(
        line.right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "1 selected / 4 items"
    );
}

#[test]
fn nested_joins_preserve_spans_and_skip_empty_groups() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"require "zess/status"
configure
  statusline files
    right '((join "/" "a" (join ":" "" git) "" "b"))
"#,
        ))
        .unwrap();
    let mut context = StatusContext {
        kind: "files".into(),
        ..Default::default()
    };
    let line = runtime.format_statusline("default", &context).unwrap();
    assert_eq!(
        line.right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "a/b"
    );
    context.plugin_status =
        serde_json::json!({"git": {"state": "ready", "additions": 3, "deletions": 2}});
    let line = runtime.format_statusline("default", &context).unwrap();
    assert_eq!(
        line.right
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "a/+3  -2/b"
    );
    assert!(
        line.right
            .iter()
            .any(|span| span.text == "+3" && span.style == "git.added")
    );
    assert!(
        line.right
            .iter()
            .any(|span| span.text == "-2" && span.style == "git.deleted")
    );
}

#[test]
fn layout_syntax_errors_do_not_replace_the_previous_layout() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            "configure\n  statusline files\n    left '(\"previous\")\n",
        ))
        .unwrap();
    for layout in [
        "configure\n  statusline files\n    bottom '(title)\n",
        "configure\n  statusline files\n    right 42\n",
        "configure\n  statusline files\n    right '((join 4 title))\n",
        "configure\n  statusline files\n    right '((style \"error\" title))\n",
    ] {
        assert!(
            runtime.load(&directory.write("invalid.w", layout)).is_err(),
            "{layout}"
        );
        let line = runtime
            .format_statusline(
                "default",
                &StatusContext {
                    kind: "files".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(line.left[0].text, "previous");
    }
}

#[test]
fn component_references_are_checked_after_registration_and_conflicts_are_rejected() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "layout.w",
            "configure\n  statusline plugin-buffer\n    center '(plugin-part)\n",
        ))
        .unwrap();
    assert!(
        runtime
            .validate_statusline_layouts()
            .unwrap_err()
            .to_string()
            .contains("unknown statusline component plugin-part")
    );
    runtime
        .load(&directory.write(
            "component.w",
            "require \"zess/status\"\nregister-statusline-component 'plugin-part : lambda (context) \"ready\"\n",
        ))
        .unwrap();
    runtime.validate_statusline_layouts().unwrap();
    let error = runtime
        .load(&directory.write(
            "duplicate.w",
            "register-statusline-component \"plugin-part\" : lambda (context) \"replacement\"\n",
        ))
        .unwrap_err();
    assert!(format!("{error:#}").contains("already registered: plugin-part"));
    let line = runtime
        .format_statusline(
            "default",
            &StatusContext {
                kind: "plugin-buffer".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(line.center[0].text, "ready");
}

#[test]
fn only_builtin_formatters_use_the_layout_for_the_current_kind() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load_builtin_plugins().unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            r#"configure
  statusline files
    left '("files layout")
  statusline preview
    left '("preview layout")
  statusline diff
    left '("diff layout")
"#,
        ))
        .unwrap();
    for (formatter, kind, expected) in [
        ("default", "files", "files layout"),
        ("preview", "preview", "preview layout"),
        ("diff", "diff", "diff layout"),
    ] {
        let context = StatusContext {
            kind: kind.into(),
            ..Default::default()
        };
        assert_eq!(
            runtime.format_statusline(formatter, &context).unwrap().left[0].text,
            expected
        );
        runtime.load(&directory.write("custom.w", &format!("register-statusline \"{formatter}\" : lambda (context) : statusline \"custom\" \"\" \"\"\n"))).unwrap();
        assert_eq!(
            runtime.format_statusline(formatter, &context).unwrap().left[0].text,
            "custom"
        );
    }
}

#[test]
fn partial_updates_preserve_default_and_previously_configured_regions() {
    let directory = SourceDirectory::new();
    for formatter in ["default", "preview", "diff"] {
        let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
        runtime.load_builtin_plugins().unwrap();
        let context = StatusContext {
            kind: formatter.into(),
            title: "Title".into(),
            active: true,
            width: 80,
            mode: Some("normal".into()),
            plugin_status: serde_json::json!("plugin status"),
            ..Default::default()
        };
        let original = runtime.format_statusline(formatter, &context).unwrap();
        runtime
            .load(&directory.write(
                "first.w",
                &format!(
                    "configure\n  statusline {formatter}\n    right '(\"configured right\")\n"
                ),
            ))
            .unwrap();
        let line = runtime.format_statusline(formatter, &context).unwrap();
        assert_eq!(
            line.left
                .iter()
                .map(|span| (&span.text, &span.style))
                .collect::<Vec<_>>(),
            original
                .left
                .iter()
                .map(|span| (&span.text, &span.style))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            line.center
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            "plugin status"
        );
        assert_eq!(line.right[0].text, "configured right");
        runtime
            .load(&directory.write(
                "second.w",
                &format!(
                    "configure\n  statusline {formatter}\n    center '(\"configured center\")\n"
                ),
            ))
            .unwrap();
        let line = runtime.format_statusline(formatter, &context).unwrap();
        assert_eq!(line.right[0].text, "configured right");
        assert_eq!(line.center[0].text, "configured center");
        runtime
            .load(&directory.write(
                "empty.w",
                &format!("configure\n  statusline {formatter}\n    left '()\n"),
            ))
            .unwrap();
        let line = runtime.format_statusline(formatter, &context).unwrap();
        assert!(line.left.is_empty());
        assert_eq!(line.center[0].text, "configured center");
        assert_eq!(line.right[0].text, "configured right");
    }
}

#[test]
fn replacing_a_region_removes_its_old_component_references() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "config.w",
            "configure\n  statusline files\n    right '(missing-part)\n\
             configure\n  statusline files\n    right '(\"replacement\")\n",
        ))
        .unwrap();
    runtime.validate_statusline_layouts().unwrap();
}
