use steel::steel_vm::register_fn::RegisterFn;

use super::*;
use std::fmt::Write as _;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use steel::{rvals::Custom, steel_vm::builtin::BuiltInModule};
use zess_plugin::{BindingCommand, ItemSelection, OUTLINE};

mod configuration;
mod plugins;
mod status_layout;

struct ScriptHost;

impl PluginHost for ScriptHost {
    fn save_workspace_document(&mut self, _: &str) -> Result<()> {
        panic!("script updates should only issue host requests")
    }
}

fn input(view_id: ViewId, event: &str) -> PluginInput {
    PluginInput {
        buffer_id: 1,
        view_id,
        generation: 1,
        preview_debounce: zess_plugin::DEFAULT_PREVIEW_DEBOUNCE,
        preview_area: None,
        event: event.into(),
        argument: Value::Null,
        query_changes: None,
        resource_argument: None,
        query: None,
        options: Value::Null,
        mode: zess_plugin::ModeId::NORMAL,
        selection: ItemSelection::default(),
        item_selection_source: zess_plugin::ItemSelectionSource::View,
        view_selection: None,
        register: None,
        context: zess_plugin::PluginContext::default(),
    }
}

#[test]
fn host_json_arrays_reach_scripts_as_lists() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "arrays.scm",
            r#"(register-event "arrays"
                (lambda (argument)
                    (and (list? argument) (list? (car argument))
                         (equal? (car argument) '(1 2)))))"#,
        ))
        .unwrap();
    assert_eq!(
        runtime
            .event("arrays", &serde_json::json!([[1, 2], []]))
            .unwrap(),
        serde_json::json!(true)
    );
}

#[test]
fn default_statusline_preserves_plugin_status_spans() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let status = serde_json::json!(["prefix", {"text": "changed", "style": "git.added"}]);
    let output = runtime
        .format_statusline(
            "default",
            &zess_plugin::StatusContext {
                plugin_status: status,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(output.center.len(), 2);
    assert_eq!(output.center[0].text, "prefix");
    assert_eq!(output.center[0].style, "");
    assert_eq!(output.center[1].text, "changed");
    assert_eq!(output.center[1].style, "git.added");
}

#[test]
fn global_status_formats_merge_and_view_overrides_take_precedence() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "formats.w",
            r#"configure
  status-formats
    pending "P:{count}"
    items "{selected}/{items}"
configure
  status-formats
    pending "Q:{count}"
"#,
        ))
        .unwrap();
    for (options, expected) in [
        (serde_json::json!({}), "Q:2 · 0/0"),
        (
            serde_json::json!({"status-formats": {"pending": "V:{count}"}}),
            "V:2 · 0/0",
        ),
    ] {
        let line = runtime
            .format_statusline(
                "default",
                &zess_plugin::StatusContext {
                    plugin_status_data: serde_json::json!({"files": {"pending_count": 2}}),
                    options,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(line.right[0].text, expected);
    }
}

#[test]
fn invalid_global_status_formats_leave_previous_values_unchanged() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "formats.w",
            "configure\n  status-formats\n    pending \"P:{count}\"\n    items \"I:{items}\"\n",
        ))
        .unwrap();
    for fields in [
        "items \"changed\"\n    pending \"{unknown}\"",
        "items \"changed\"\n    pending 42",
        "items \"changed\"\n    unknown \"bad\"",
        "42 \"bad\"",
        "pending",
    ] {
        assert!(
            runtime
                .load(&directory.write(
                    "invalid-formats.w",
                    &format!("configure\n  status-formats\n    {fields}\n"),
                ))
                .is_err()
        );
        let line = runtime
            .format_statusline(
                "default",
                &zess_plugin::StatusContext {
                    plugin_status_data: serde_json::json!({"files": {"pending_count": 2}}),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(line.right[0].text, "P:2 · I:0");
    }
}

#[test]
fn custom_statuslines_share_the_configured_formats_and_defaults() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "formats.w",
            r#"require "zess/status"
configure
  status-formats
    pending "P:{count}"
register-statusline "custom"
  lambda : context
    statusline (status-format context 'git-failed) ""
      status-format context 'pending : obj 'count 2
"#,
        ))
        .unwrap();
    for (options, expected) in [
        (serde_json::json!({}), "P:2"),
        (
            serde_json::json!({"status-formats": {"pending": "V:{count}"}}),
            "V:2",
        ),
    ] {
        let line = runtime
            .format_statusline(
                "custom",
                &zess_plugin::StatusContext {
                    options,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(line.left[0].text, "Could not load changes");
        assert_eq!(line.right[0].text, expected);
    }
}

#[test]
fn hiding_file_status_parts_does_not_leave_separators() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    for (pending, options, expected) in [
        (0, serde_json::json!({}), "0 selected / 0 items"),
        (
            2,
            serde_json::json!({"status-formats": {"pending": ""}}),
            "0 selected / 0 items",
        ),
        (
            2,
            serde_json::json!({"status-formats": {"items": ""}}),
            "2 pending",
        ),
        (
            2,
            serde_json::json!({"status-formats": {"pending": "", "items": ""}}),
            "",
        ),
    ] {
        let line = runtime
            .format_statusline(
                "default",
                &zess_plugin::StatusContext {
                    plugin_status: serde_json::json!("legacy"),
                    plugin_status_data: serde_json::json!({"files": {"pending_count": pending}}),
                    options,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            line.center
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            ""
        );
        assert_eq!(
            line.right
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            expected
        );
    }
}

#[test]
fn git_status_formats_keep_the_counts_and_their_semantic_styles() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    for (status, loading, options, expected) in [
        (
            serde_json::json!({"state": "loading"}),
            false,
            serde_json::json!({}),
            "",
        ),
        (
            serde_json::json!({"state": "loading"}),
            true,
            serde_json::json!({}),
            "Loading changes…",
        ),
        (
            serde_json::json!({"state": "failed"}),
            false,
            serde_json::json!({"status-formats": {"git-failed": "Failed"}}),
            "Failed",
        ),
        (
            serde_json::json!({"state": "ready"}),
            false,
            serde_json::json!({}),
            "Line counts unavailable",
        ),
        (
            serde_json::json!({"state": "ready", "additions": 12, "deletions": 3}),
            false,
            serde_json::json!({}),
            "+12  -3",
        ),
        (
            serde_json::json!({"state": "refreshing", "additions": 12, "deletions": 3, "unknown_files": 2}),
            true,
            serde_json::json!({"status-formats": {"git-refreshing": "Wait ", "git-added": "add:{count}", "git-deleted": "del:{count}", "git-uncounted": " unknown:{count}"}}),
            "Wait add:12  del:3 unknown:2",
        ),
        (
            serde_json::json!({"state": "ready", "write_epoch": 0, "additions": 12, "deletions": 3}),
            true,
            serde_json::json!({"status-formats": {"git-writing": "Writing "}}),
            "+12  -3",
        ),
        (
            serde_json::json!({"state": "ready", "write_epoch": 0, "write_command": "git add -A", "additions": 12, "deletions": 3}),
            true,
            serde_json::json!({}),
            "git add -A…  +12  -3",
        ),
        (
            serde_json::json!({"state": "ready", "write_command": "git reset --quiet HEAD", "additions": 12, "deletions": 3}),
            true,
            serde_json::json!({"status-formats": {"git-writing": "<{command}> "}}),
            "<git reset --quiet HEAD> +12  -3",
        ),
    ] {
        let context = zess_plugin::StatusContext {
            plugin_status: serde_json::json!({"git": status}),
            loading,
            options,
            ..Default::default()
        };
        for line in [
            runtime.format_statusline("default", &context).unwrap(),
            runtime
                .configuration()
                .bindings
                .status
                .format_local("default", &context)
                .unwrap(),
        ] {
            assert_eq!(
                line.left.iter().any(|span| span.text.contains('…')),
                status.get("write_epoch").is_some() && status.get("write_command").is_none()
            );
            assert_eq!(
                line.right
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>(),
                expected
            );
            if status.get("additions").is_some() {
                assert_eq!(line.right[1].style, "git.added");
                assert_eq!(line.right[3].style, "git.deleted");
            }
        }
    }
}

#[test]
fn dynamic_callbacks_preserve_nested_json_numbers_exactly() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, value| value).unwrap();
    runtime.load(&directory.write("numbers.scm", r#"
        (register-command "echo" 'workspace "Echo dynamic data" (lambda (argument) (host-call "echo" argument)))
        (register-event "echo" (lambda (argument) (host-call "echo" argument)))
    "#)).unwrap();
    let value = serde_json::json!({"nested": [i64::MIN, i64::MAX, u64::MAX, 9007199254740993_u64, 1.25, null, true]});
    assert_eq!(runtime.event("echo", &value).unwrap(), value);
    assert!(runtime.event_effect("echo", &value).unwrap().is_none());
    assert!(runtime.event_effect("missing", &value).unwrap().is_none());
    let CommandOutput::Value(actual) = runtime.command("echo", &value).unwrap() else {
        panic!("echo returned a request");
    };
    assert_eq!(actual, value);
}

#[test]
fn default_statusline_keeps_integer_positions_in_a_one_column_view() {
    use zess_plugin::{StatusContent, StatusContext};

    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let line = runtime
        .format_statusline(
            "default",
            &StatusContext {
                active: true,
                width: 1,
                mode: Some("normal".into()),
                content: StatusContent::text((0, 1), 1, false),
                ..StatusContext::default()
            },
        )
        .unwrap();
    assert_eq!(line.left[0].text, "N");
    assert_eq!(line.right[0].text, "1 sel  1:2  UTF-8");
}

#[test]
fn dynamic_callbacks_report_numbers_outside_the_json_range() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, value| value).unwrap();
    runtime
        .load(&directory.write(
            "invalid-numbers.scm",
            r#"
        (register-event "too-large" (lambda (_) (hash 'nested (list 18446744073709551616))))
        (register-event "too-small" (lambda (_) -9223372036854775809))
        (register-event "infinite" (lambda (_) +inf.0))
        (register-event "nan" (lambda (_) +nan.0))
    "#,
        ))
        .unwrap();
    for name in ["too-large", "too-small", "infinite", "nan"] {
        let error = runtime.event(name, &Value::Null).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<SteelErr>().unwrap().kind(),
                ErrorKind::ConversionError
            ),
            "{name}: {error:#}"
        );
    }
}

#[test]
fn script_json_functions_match_sandboxed_steel() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let mut steel = Engine::new_sandboxed();
    let expressions = [
        r#"(to-string (string->jsexpr "[1, 1.25, [true, null]]"))"#,
        r#"(to-string (json:string->jsexpr "[1, 1.25, [true, null]]"))"#,
        "(to-string (value->jsexpr-string (list 1 1.25 (list #t))))",
        "(to-string (json:value->jsexpr-string (list 1 1.25 (list #t))))",
    ];
    let mut source = String::from("(require-builtin steel/json as json:)\n");
    for (index, expression) in expressions.iter().enumerate() {
        writeln!(
            source,
            "(register-event \"{index}\" (lambda (_) {expression}))"
        )
        .unwrap();
    }
    runtime.load(&directory.write("json.scm", &source)).unwrap();
    steel.run("(require-builtin steel/json as json:)").unwrap();
    for (index, expression) in expressions.iter().enumerate() {
        let result = steel.run(*expression).unwrap();
        let expected = String::from_steelval(result.last().unwrap()).unwrap();
        assert_eq!(
            runtime.event(&index.to_string(), &Value::Null).unwrap(),
            Value::String(expected)
        );
    }
}

#[test]
fn buffer_dynamic_fields_preserve_nested_json_numbers() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, value| value).unwrap();
    runtime
        .load(&directory.write(
            "dynamic-buffer.w",
            r#"
require "zess/buffer"
require "zess/ui"
register-buffer "dynamic"
  lambda : input
    buffer-result null null null
      output-watches
        buffer-output
          buffer-display "" "" '() #f : input-argument input
          . #f
          list
            request-action "echo" : input-argument input
            request-open-buffer "dynamic" : input-argument input
            configure-view : input-options input
        list : watch-query "echo" : input-argument input
"#,
        ))
        .unwrap();
    let value = serde_json::json!({"numbers": [i64::MIN, u64::MAX, 9007199254740993_u64]});
    let mut input = input(1, "refresh");
    input.argument = value.clone();
    input.options = value.clone();
    let output = runtime
        .dispatch("dynamic", &input, &mut ScriptHost)
        .unwrap();
    assert_eq!(output.display.unwrap().status, value);
    assert!(matches!(
        output.watches.unwrap().as_slice(),
        [zess_plugin::QueryWatch::Script { argument, .. }] if argument == &value
    ));
    assert!(
        matches!(&output.requests[0], HostRequest::Action { argument, .. } if argument == &value)
    );
    assert!(
        matches!(&output.requests[1], HostRequest::OpenBuffer { argument, .. } if argument == &value)
    );
    assert!(
        matches!(&output.requests[2], HostRequest::ConfigureView { options } if options == &value)
    );

    input.event = "fs_changed".into();
    input.argument = Value::Null;
    input.query_changes = Some(zess_plugin::QueryChanges::Watched(vec![
        zess_plugin::QueryWatch::Script {
            operation: "echo".into(),
            argument: value.clone(),
        },
    ]));
    let notification = runtime
        .dispatch("dynamic", &input, &mut ScriptHost)
        .unwrap();
    assert_eq!(
        notification.display.unwrap().status,
        serde_json::json!({"queries": [{"operation": "echo", "argument": value}]}),
    );

    input.query_changes = None;
    for (event, argument, expected) in [
        (
            "file_directories",
            zess_plugin::ResourceArgument::FileDirectories(vec![
                String::new(),
                "nested files".into(),
            ]),
            serde_json::json!(["", "nested files"]),
        ),
        (
            "next-page",
            zess_plugin::ResourceArgument::SearchNextPage(zess_plugin::SearchCursor {
                path: "nested files/needle.txt".into(),
                line: 4002,
                column: None,
            }),
            serde_json::json!({"start": {"path": "nested files/needle.txt", "line": 4002}}),
        ),
    ] {
        input.event = event.into();
        input.resource_argument = Some(argument);
        let output = runtime
            .dispatch("dynamic", &input, &mut ScriptHost)
            .unwrap();
        assert_eq!(output.display.unwrap().status, expected);
    }
}

#[test]
fn statusline_context_keeps_available_content_fields_and_exact_ids() {
    use zess_plugin::{StatusContent, StatusContext};
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load(&directory.write("context.scm", r#"
        (register-statusline "context"
          (lambda (context)
            (hash 'left (to-string (hash-ref context 'buffer_id))
                  'center (hash-ref context 'plugin_status)
                  'right (if (hash-contains? context 'position)
                             (list (to-string (hash-ref (hash-ref context 'position) 'row))
                                   (hash-ref context 'encoding))
                             (if (hash-contains? context 'source_position)
                                 (list (to-string (hash-ref (hash-ref context 'source_position) 'old_line))
                                       (to-string (hash-ref context 'new_line)))
                                 (list (to-string (hash-ref context 'selected_count))
                                       (to-string (hash-ref context 'item_count))))))))
    "#)).unwrap();
    let mut context = StatusContext {
        buffer_id: u64::MAX,
        plugin_status: serde_json::json!([{"text": "ready", "style": "status"}]),
        content: StatusContent::text((11, 3), 2, false),
        ..Default::default()
    };
    for (content, expected) in [
        (context.content, ["12", "UTF-8"]),
        (
            StatusContent::Diff {
                old_line: None,
                new_line: Some(7),
                selection_count: 1,
            },
            ["#<void>", "7"],
        ),
        (
            StatusContent::Items {
                selection_count: 3,
                primary: Some("item".into()),
                item_count: 20,
            },
            ["3", "20"],
        ),
    ] {
        context.content = content;
        let line = runtime.format_statusline("context", &context).unwrap();
        assert_eq!(line.left[0].text, u64::MAX.to_string());
        assert_eq!(line.center[0].text, "ready");
        assert_eq!(line.center[0].style, "status");
        assert_eq!(
            line.right
                .iter()
                .map(|span| span.text.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn statusline_regions_accept_legacy_shapes_and_reject_missing_span_text() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load(&directory.write("regions.scm", r#"
        (register-statusline "regions" (lambda (_) (hash 'left (list "plain" (hash 'text "styled" 'style "accent")) 'right (list->vector (list "vector")))))
        (register-statusline "empty" (lambda (_) (hash 'left null)))
        (register-statusline "invalid" (lambda (_) (hash 'left (list (hash 'style "accent")))))
    "#)).unwrap();
    let context = zess_plugin::StatusContext::default();
    let line = runtime.format_statusline("regions", &context).unwrap();
    assert_eq!(line.left.len(), 2);
    assert_eq!(line.left[0].text, "plain");
    assert_eq!(line.left[0].style, "");
    assert_eq!(line.left[1].text, "styled");
    assert_eq!(line.left[1].style, "accent");
    assert!(line.center.is_empty());
    assert_eq!(line.right[0].text, "vector");
    let line = runtime.format_statusline("empty", &context).unwrap();
    assert!(line.left.is_empty() && line.center.is_empty() && line.right.is_empty());
    assert!(runtime.format_statusline("invalid", &context).is_err());
}

#[test]
fn deferred_yanks_keep_the_register_captured_by_the_script() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "deferred-yank.w",
            r#"
require "zess/buffer"
require "zess/ui"
register-buffer "deferred-yank"
  lambda : input
    if (equal? (input-event input) "yank")
      buffer-result null (or (input-register input) #\") null
        buffer-output #f #f '()
      buffer-result null #f null
        buffer-output #f #f
          list : request-yank (list "saved") : buffer-input-view input
"#,
        ))
        .unwrap();
    for register in [Some('+'), Some('*'), Some('a'), None] {
        let mut launch = input(1, "yank");
        launch.register = register;
        assert!(
            runtime
                .dispatch("deferred-yank", &launch, &mut ScriptHost)
                .unwrap()
                .requests
                .is_empty()
        );
        let mut tick = input(1, "tick");
        tick.register = Some('z');
        let output = runtime
            .dispatch("deferred-yank", &tick, &mut ScriptHost)
            .unwrap();
        assert!(matches!(
            output.requests.as_slice(),
            [HostRequest::Yank { values, register: Some(destination) }]
                if values == &["saved"] && *destination == register.unwrap_or('"')
        ));
    }
}

#[test]
fn yank_requests_accept_an_optional_character_register() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "register-yank.w",
            r#"
require "zess/ui"
register-command "default-yank" 'workspace "Yank to the current register"
  lambda : argument
    request-yank : list "saved"
register-command "named-yank" 'workspace "Yank to a named register"
  lambda : argument
    request-yank (list "saved") #\a
register-command "invalid-yank" 'workspace "Reject a string register"
  lambda : argument
    request-yank (list "saved") "a"
"#,
        ))
        .unwrap();
    for (command, destination) in [("default-yank", None), ("named-yank", Some('a'))] {
        assert!(matches!(
            runtime.command(command, &Value::Null).unwrap(),
            CommandOutput::Request(HostRequest::Yank { values, register })
                if values == ["saved"] && register == destination
        ));
    }
    let Err(error) = runtime.command("invalid-yank", &Value::Null) else {
        panic!("string register was accepted");
    };
    assert!(
        error
            .root_cause()
            .to_string()
            .contains("Expected character"),
        "{error:#}"
    );
}

#[test]
fn minibuffer_requests_accept_an_optional_key_scope() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "input.w",
            r#"
require "zess/ui"
register-command "plain-input" 'workspace "Ask for input"
  lambda : argument
    request-mini-buffer "answer" "initial"
register-command "scoped-input" 'workspace "Ask for scoped input"
  lambda : argument
    request-mini-buffer "answer" "initial" "custom.input"
register-command "extra-input-argument" 'workspace "Reject an extra argument"
  lambda : argument
    request-mini-buffer "answer" "initial" "custom.input" "extra"
"#,
        ))
        .unwrap();
    for (command, expected_scope) in [
        ("plain-input", None),
        ("scoped-input", Some("custom.input")),
    ] {
        let CommandOutput::Request(request @ HostRequest::MiniBuffer { .. }) =
            runtime.command(command, &Value::Null).unwrap()
        else {
            panic!("script did not return a minibuffer request");
        };
        let legacy = serde_json::json!({
            "type": "mini_buffer",
            "purpose": "answer",
            "text": "initial",
            "key_scope": expected_scope
        });
        assert_eq!(serde_json::to_value(&request).unwrap(), legacy);
        assert_eq!(
            serde_json::from_value::<HostRequest>(legacy).unwrap(),
            request,
        );
    }
    assert!(
        runtime
            .command("extra-input-argument", &Value::Null)
            .is_err()
    );
}

#[test]
fn scripts_can_declare_typed_responsive_preview_groups() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "pair.w",
            r#"
require "zess/buffer"
require "zess/ui"
register-command "pair" 'workspace "Show paired previews"
  lambda : argument
    request-preview-group
      list
        preview-pane-header
          preview-pane "before" "note.txt" : preview-text "old"
          . "Before"
        preview-pane-loading
          preview-pane-scope
            preview-pane "after" "note.txt" : preview-text "new"
            . "custom-preview"
          . #t
      preview-layout-responsive 60
      . #f
"#,
        ))
        .unwrap();
    let CommandOutput::Request(HostRequest::PreviewGroup {
        panes,
        layout,
        focus,
    }) = runtime.command("pair", &Value::Null).unwrap()
    else {
        panic!("script did not return a preview group")
    };
    assert!(matches!(
        layout,
        zess_plugin::PreviewLayout::Responsive { min_pane_width: 60 }
    ));
    assert!(!focus);
    assert_eq!(panes.len(), 2);
    let zess_plugin::PreviewPane::View {
        id,
        header,
        content,
        ..
    } = &panes[0]
    else {
        panic!("expected an interactive pane")
    };
    assert_eq!(id, "before");
    assert_eq!(header, "Before");
    assert!(matches!(content, zess_plugin::PreviewContent::Text { text } if text == "old"));
    let zess_plugin::PreviewPane::View {
        id,
        key_scope,
        loading,
        content,
        ..
    } = &panes[1]
    else {
        panic!("expected an interactive pane")
    };
    assert_eq!(id, "after");
    assert_eq!(key_scope.as_deref(), Some("custom-preview"));
    assert!(*loading);
    assert!(matches!(content, zess_plugin::PreviewContent::Text { text } if text == "new"));
}

#[test]
fn script_structs_and_closures_survive_between_buffer_updates() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "counter.w",
            r#"
require "zess/buffer"
struct counter (next) #:transparent
struct location (count) #:transparent
register-buffer "counter"
  lambda : input
    let*
      : old : buffer-input-state input
        local : buffer-input-view input
        count : if (counter? old) ((counter-next old)) 1
        local-count : if (location? local) (+ (location-count local) 1) 1
      buffer-result
        counter : lambda () : + count 1
        location local-count
        . null
        buffer-output
          buffer-display "Counter" ""
            list : display-row "value" (to-string (list count local-count)) "" 0
            . #f ""
          . #f '()
"#,
        ))
        .unwrap();
    let output = runtime
        .dispatch("counter", &input(10, "init"), &mut ScriptHost)
        .unwrap();
    assert_eq!(output.display.unwrap().rows[0].text, "(1 1)");
    runtime.engine.run("(#%gc-collect)").unwrap();
    let output = runtime
        .dispatch("counter", &input(20, "init"), &mut ScriptHost)
        .unwrap();
    assert_eq!(output.display.unwrap().rows[0].text, "(2 1)");
    let output = runtime
        .dispatch("counter", &input(10, "render"), &mut ScriptHost)
        .unwrap();
    assert_eq!(output.display.unwrap().rows[0].text, "(3 2)");
}

#[derive(Clone)]
struct Counter(Arc<AtomicUsize>);
impl Custom for Counter {}

#[test]
fn native_objects_pass_through_script_apis_without_serialization() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let mut module = BuiltInModule::new("example/counter");
    module.register_fn("increment!", |counter: &Counter| {
        counter.0.fetch_add(1, Ordering::Relaxed);
        counter.clone()
    });
    runtime.register_native_module(module);
    runtime
        .load(&directory.write(
            "counter.w",
            "require-builtin example/counter\nregister-api \"counter.increment\" increment!\n",
        ))
        .unwrap();
    let counter = Counter(Arc::new(AtomicUsize::new(0)));
    let result: Counter = runtime.api("counter.increment", counter.clone()).unwrap();
    assert!(Arc::ptr_eq(&counter.0, &result.0));
    assert_eq!(result.0.load(Ordering::Relaxed), 1);
}

#[test]
fn invalid_buffer_output_does_not_replace_the_previous_script_state() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "counter.w",
            r#"
require "zess/buffer"
struct counter (value) #:transparent
register-buffer "counter"
  lambda : input
    let*
      : old : buffer-input-state input
        value : if (counter? old) (+ (counter-value old) 1) 1
      buffer-result (counter value) null null
        if (equal? (input-event input) "invalid")
          . "wrong output type"
          buffer-output
            buffer-display "Counter" "" (list (display-row "value" (to-string value) "" 0)) #f ""
            . #f '()
"#,
        ))
        .unwrap();
    runtime
        .dispatch("counter", &input(10, "init"), &mut ScriptHost)
        .unwrap();
    let Err(error) = runtime.dispatch("counter", &input(10, "invalid"), &mut ScriptHost) else {
        panic!("counter should reject invalid script output");
    };
    assert_eq!(
        error.downcast_ref::<SteelErr>().unwrap().kind(),
        ErrorKind::ConversionError
    );
    let output = runtime
        .dispatch("counter", &input(10, "render"), &mut ScriptHost)
        .unwrap();
    assert_eq!(output.display.unwrap().rows[0].text, "2");
}

#[test]
fn view_configuration_updates_only_declared_fields() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "options.w",
            "configure\n  example\n    statusline \"old\"\n    gutter #f\n\
             configure\n  example\n    statusline \"new\"\n",
        ))
        .unwrap();
    assert_eq!(
        runtime.view_options("example"),
        serde_json::json!({ "statusline": "new", "gutter": false })
    );
}

#[test]
fn view_options_apply_to_every_kind_only_when_all_names_are_valid() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "options.w",
            "configure\n  (help \"second\")\n    statusline \"shared\"\n",
        ))
        .unwrap();
    for kind in ["help", "second"] {
        assert_eq!(
            runtime.view_options(kind),
            serde_json::json!({ "statusline": "shared" })
        );
    }
    assert!(
        runtime
            .load(&directory.write(
                "invalid.w",
                "configure\n  (help 42)\n    statusline \"changed\"\n"
            ))
            .is_err()
    );
    assert_eq!(
        runtime.view_options("help"),
        serde_json::json!({ "statusline": "shared" })
    );
}

#[test]
fn session_options_control_retention_after_client_exit() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    assert_eq!(
        runtime.on_client_exit(),
        zess_plugin::OnClientExit::StopIfUnused
    );
    runtime
        .load(&directory.write(
            "session.w",
            "configure\n  session\n    on-client-exit 'keep\n",
        ))
        .unwrap();
    assert_eq!(runtime.on_client_exit(), zess_plugin::OnClientExit::Keep);
    assert!(
        runtime
            .load(&directory.write(
                "invalid.w",
                "configure\n  session\n    on-client-exit 'stop\n"
            ))
            .is_err()
    );
    assert_eq!(runtime.on_client_exit(), zess_plugin::OnClientExit::Keep);
}

#[test]
fn editor_options_validate_types_before_replacing_settings() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    assert_eq!(
        runtime.editor_options(),
        EditorOptions {
            directory_page: zess_plugin::DirectoryPage::Files,
            mouse: true,
            review_notifications: true,
            scroll_lines: 3,
            preview_debounce: Duration::from_millis(150),
        }
    );
    runtime
        .load(&directory.write(
            "options.w",
            "configure\n  editor\n    directory-page \"git\"\n    mouse #f\n    review-notifications #f\n    scroll-lines 5\n    preview-debounce-ms 0\n",
        ))
        .unwrap();
    assert_eq!(
        runtime.editor_options(),
        EditorOptions {
            directory_page: zess_plugin::DirectoryPage::Git,
            mouse: false,
            review_notifications: false,
            scroll_lines: 5,
            preview_debounce: Duration::ZERO,
        }
    );
    runtime
        .load(&directory.write(
            "options.w",
            "configure\n  editor\n    preview-debounce-ms 275\n",
        ))
        .unwrap();
    assert_eq!(
        runtime.editor_options().preview_debounce,
        Duration::from_millis(275)
    );
    for (source, error) in [
        (
            "configure\n  editor\n    mouse 1\n",
            "mouse must be a boolean",
        ),
        (
            "configure\n  editor\n    scroll-lines 0\n",
            "scroll-lines must be a positive integer no greater than isize::MAX",
        ),
        (
            "configure\n  editor\n    scroll-lines -1\n",
            "scroll-lines must be a positive integer no greater than isize::MAX",
        ),
        (
            "configure\n  editor\n    scroll-lines 1.5\n",
            "scroll-lines must be a positive integer no greater than isize::MAX",
        ),
        (
            "configure\n  editor\n    preview-debounce-ms -1\n",
            "preview-debounce-ms must be a non-negative integer",
        ),
        (
            "configure\n  editor\n    preview-debounce-ms 1.5\n",
            "preview-debounce-ms must be a non-negative integer",
        ),
    ] {
        assert_eq!(
            runtime
                .load(&directory.write("invalid.w", source))
                .unwrap_err()
                .root_cause()
                .to_string(),
            format!("Error: TypeMismatch: {error}")
        );
        assert_eq!(
            runtime.editor_options(),
            EditorOptions {
                directory_page: zess_plugin::DirectoryPage::Git,
                mouse: false,
                review_notifications: false,
                scroll_lines: 5,
                preview_debounce: Duration::from_millis(275),
            }
        );
    }
}

#[test]
fn plugin_cli_only_exposes_explicit_namespaces() -> Result<()> {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null)?;
    runtime.register_native_command(
        "private",
        "Editor only",
        zess_plugin::CommandScope::Workspace,
    );
    runtime.register_cli(
        "echo",
        Rc::new(|args, stdin| Ok(serde_json::json!([args, stdin]))),
    );
    runtime.finish_configuration()?;

    assert!(runtime.call_cli("private", &[], None).is_err());
    assert_eq!(
        runtime.call_cli("echo", &["--stdin".into()], Some("raw\n"))?,
        serde_json::json!([["--stdin"], "raw\n"])
    );
    Ok(())
}

#[test]
fn duplicate_plugin_cli_namespaces_prevent_configuration_publication() -> Result<()> {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null)?;
    for name in ["first", "second"] {
        runtime.register_cli("conflict", Rc::new(move |_, _| Ok(Value::from(name))));
    }
    assert!(runtime.finish_configuration().is_err());
    assert!(runtime.call_cli("conflict", &[], None).is_err());
    Ok(())
}

#[test]
fn commands_can_register_commands_while_they_run() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "commands.scm",
            r#"(register-command "install" 'workspace "Install a command"
            (lambda (argument)
                (register-command "installed" 'workspace "Installed command" (lambda (value) value))
                argument))"#,
        ))
        .unwrap();
    assert!(
        matches!(runtime.command("install", &Value::String("first".into())).unwrap(), CommandOutput::Value(Value::String(value)) if value == "first")
    );
    assert!(
        matches!(runtime.command("installed", &Value::String("second".into())).unwrap(), CommandOutput::Value(Value::String(value)) if value == "second")
    );
    runtime.with_commands(|commands| {
        assert_eq!(
            commands.resolve("installed").unwrap().description,
            "Installed command"
        );
    });
}

#[test]
fn command_implementations_preserve_their_argument_sources() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.register_native_command(
        "action",
        "Native action",
        zess_plugin::CommandScope::Workspace,
    );
    PluginRegistrar::command(
        &mut runtime,
        "request",
        "Fixed request",
        zess_plugin::CommandScope::Workspace,
        HostRequest::Action {
            name: "fixed".into(),
            argument: Value::from(1),
        },
    );
    runtime.buffer_command("event", "Buffer event", "browser", "open");

    assert!(
        matches!(runtime.command("action", &Value::from(2)).unwrap(), CommandOutput::Native { name, argument } if name == "action" && argument == 2)
    );
    assert!(
        matches!(runtime.command("request", &Value::from(2)).unwrap(), CommandOutput::Request(HostRequest::Action { name, argument }) if name == "fixed" && argument == 1)
    );
    assert!(
        matches!(runtime.command("event", &Value::from(2)).unwrap(), CommandOutput::Request(HostRequest::BufferEvent { kind, event, argument }) if kind == "browser" && event == "open" && argument == 2)
    );
}

#[test]
fn detaching_a_view_from_one_buffer_preserves_its_state_in_other_buffers() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "counter.w",
            r#"require "zess/buffer"
register-buffer "counter"
  lambda : input
    let*
      : old : buffer-input-view input
        count : if (number? old) (+ old 1) 1
      buffer-result null count null
        buffer-output
          buffer-display "Counter" "" (list (display-row "value" (to-string count) "" 0)) #f ""
          . #f '()
"#,
        ))
        .unwrap();
    let first = input(10, "init");
    let second = PluginInput {
        buffer_id: 2,
        ..input(10, "init")
    };
    assert_eq!(
        runtime
            .dispatch("counter", &first, &mut ScriptHost)
            .unwrap()
            .display
            .unwrap()
            .rows[0]
            .text,
        "1"
    );
    assert_eq!(
        runtime
            .dispatch("counter", &second, &mut ScriptHost)
            .unwrap()
            .display
            .unwrap()
            .rows[0]
            .text,
        "1"
    );
    runtime.remove_buffer_view(1, 10);
    assert_eq!(
        runtime
            .dispatch("counter", &first, &mut ScriptHost)
            .unwrap()
            .display
            .unwrap()
            .rows[0]
            .text,
        "1"
    );
    assert_eq!(
        runtime
            .dispatch("counter", &second, &mut ScriptHost)
            .unwrap()
            .display
            .unwrap()
            .rows[0]
            .text,
        "2"
    );
}

#[test]
fn passive_preview_surfaces_reject_view_key_scopes() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "surface.w",
            r#"
require "zess/buffer"
require "zess/ui"
register-command "invalid-surface" 'workspace "Assign a view key scope to a surface"
  lambda : argument
    request-preview-group
      list
        preview-pane-scope
          preview-surface "main" "note.txt" : preview-text "content"
          . "custom-preview"
      preview-layout-rows
      . #f
"#,
        ))
        .unwrap();
    let error = runtime
        .command("invalid-surface", &Value::Null)
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("only preview views have a key scope"),
        "{error}"
    );
}

#[test]
fn transmitted_bindings_resolve_configured_keys_and_command_aliases() {
    use zess_plugin::{BindingCommand, Configuration, OnClientExit};

    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "keys.w",
            r##"
require "zess/keys"
require "zess/ui"
register-command "announce" 'workspace "Show a message"
  request-message "ready"
register-key-scope "review" "Review changes"
configure
  session
    on-client-exit "keep"
  editor
    theme "zed-one-dark"
    scroll-lines 5
  theme zed-one-dark diff.added
    bg "#123456"
  aliases
    first "announce"
    "say" "first"
    first "another-command"
register-action "inspect" 'workspace "Inspect the change"
  lambda : argument
    . argument
configure
  keys global (normal select)
    "z" "say"
    "x" "say"
  keys review normal
    "x" #f
    ("z" ("i" "F5")) "inspect" (hide-in-which-key #t)
    (("C-x" "A-x") ("i" "C-i" "Tab")) "inspect"
  keys review accept
    "z" "say"
"##,
        ))
        .unwrap();
    runtime.validate_bindings().unwrap();
    let bytes = serde_json::to_vec(&runtime.configuration()).unwrap();
    let config: Configuration = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(config.theme.as_deref(), Some("zed-one-dark"));
    assert_eq!(config.editor.scroll_lines, 5);
    assert_eq!(config.on_client_exit, OnClientExit::Keep);
    assert!(config.theme_overrides["zed-one-dark"].contains_key("diff.added"));
    let mut catalog = config.bindings;
    let keys = catalog.bind_keymap(&runtime.identities());
    assert_eq!(keys.scope_label("review"), "Review changes");
    assert!(matches!(
        keys.resolve(&["global"], "normal", &["z".into()]),
        KeyResolution::Command("say")
    ));
    let scopes = ["global", "review"];
    let scope_ids = scopes.map(|scope| keys.identities().intern_scope(scope));
    let hints = keys.which_key_bindings(&scope_ids, ModeId::NORMAL, &[], &scope_ids);
    assert_eq!(
        hints
            .iter()
            .map(|binding| binding.keys.join(" "))
            .collect::<Vec<_>>(),
        ["C-x i"]
    );
    for prefix in ["C-x", "A-x"] {
        let hints =
            keys.which_key_bindings(&scope_ids, ModeId::NORMAL, &[prefix.into()], &scope_ids);
        assert_eq!(
            hints
                .iter()
                .map(|binding| binding.keys[1].as_str())
                .collect::<Vec<_>>(),
            ["i"]
        );
        for key in ["i", "C-i", "Tab"] {
            assert!(matches!(
                keys.resolve(&scopes, "normal", &[prefix.into(), key.into()]),
                KeyResolution::Command("inspect")
            ));
        }
    }
    assert!(matches!(
        keys.resolve(&scopes, "normal", &["x".into()]),
        KeyResolution::Unbound
    ));
    assert!(matches!(
        keys.resolve(&scopes, "normal", &["z".into()]),
        KeyResolution::Prefix
    ));
    for key in ["i", "F5"] {
        assert!(matches!(
            keys.resolve(&scopes, "normal", &["z".into(), key.into()]),
            KeyResolution::Command("inspect")
        ));
    }
    assert!(matches!(
        keys.resolve(&scopes, "accept", &["z".into()]),
        KeyResolution::Command("say")
    ));
    let command = catalog.commands.resolve_command_line("say").unwrap();
    assert_eq!(command.id, "announce");
    assert_eq!(command.description, "Show a message");
    assert!(
        matches!(catalog.implementation("say"), Some(BindingCommand::Request(HostRequest::Message { text })) if text == "ready")
    );
    assert!(catalog.commands.resolve_command_line("inspect").is_none());
    assert!(matches!(
        catalog.implementation("inspect"),
        Some(BindingCommand::Script)
    ));
}

#[test]
fn selected_lines_commands_receive_the_source_and_command_argument() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "excerpt.w",
            r#"
require "zess/ui"
register-command "excerpt" 'workspace "Show selected lines"
  selected-lines
    lambda : input
      let
        : lines : get input 'selected_lines
        request-message
          string-append
            get input 'argument
            get (get lines 'source) 'path
            get lines 'code
"#,
        ))
        .unwrap();
    let bindings = runtime.configuration().bindings;
    assert!(matches!(
        bindings.implementation("excerpt"),
        Some(BindingCommand::SelectedLines)
    ));
    let argument = serde_json::json!({
        "argument": "read ",
        "selected_lines": {
            "source": {"kind": "document", "path": "file.w"},
            "start_line": 2,
            "end_line": 2,
            "code": " foo\r\n"
        }
    });
    assert!(matches!(
        runtime.command("excerpt", &argument).unwrap(),
        CommandOutput::Request(HostRequest::Message { text }) if text == "read file.w foo\r\n"
    ));
}

#[test]
fn transmitted_bindings_advertise_filtering_for_the_registered_buffer_kind() {
    use zess_plugin::BindingCatalog;

    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let revision = runtime.binding_revision();
    runtime
        .load(&directory.write(
            "modes.w",
            r#"
require "zess/keys"
register-mode "custom-list" "filter"
register-mode "other-list" "select"
"#,
        ))
        .unwrap();

    assert!(runtime.binding_revision() > revision);
    assert!(runtime.supports_item_filter("custom-list"));
    assert!(!runtime.supports_item_filter("other-list"));
    let mut payload = serde_json::to_value(runtime.configuration().bindings).unwrap();
    assert_eq!(
        payload["filterable_kinds"],
        serde_json::json!(["custom-list"])
    );
    let catalog: BindingCatalog = serde_json::from_value(payload.clone()).unwrap();
    let custom_list = "custom-list".into();
    assert!(catalog.supports_item_filter(&custom_list));
    assert!(!catalog.supports_item_filter(&"other-list".into()));

    payload.as_object_mut().unwrap().remove("filterable_kinds");
    let catalog: BindingCatalog = serde_json::from_value(payload).unwrap();
    assert!(!catalog.supports_item_filter(&custom_list));
}

#[test]
fn interpreter_replacement_preserves_key_context_identities() {
    let directory = SourceDirectory::new();
    let mut previous = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    previous
        .load(&directory.write(
            "previous.scm",
            r#"
(require "zess/keys")
(register-mode "browser" "select")
(configure (keys browser select ("j" "old")))
"#,
        ))
        .unwrap();
    let identities = previous.identities();
    let kind = identities.buffer_kind("browser").unwrap();
    let scope = identities.scope("browser").unwrap();
    let mode = identities.mode("select").unwrap();
    drop(previous);

    let mut reloaded = ScriptRuntime::with_identities(|_, _| Value::Null, identities).unwrap();
    reloaded
        .load(&directory.write(
            "reloaded.scm",
            r#"
(require "zess/keys")
(register-mode "other" "normal")
(register-mode "browser" "select")
(configure (keys browser select ("j" "new")))
"#,
        ))
        .unwrap();
    assert!(reloaded.modes()[1].kind == kind);
    assert_eq!(reloaded.modes()[1].name, mode);
    assert!(
        matches!(reloaded.resolve_keys_ids(&[scope], mode, &["j".into()]), KeyResolution::Command(command) if command == "new")
    );
}

#[test]
fn a_plugin_action_can_be_bound_before_it_is_exposed_on_the_command_line() {
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.register_action(
        "panel.close",
        "Close the panel",
        zess_plugin::CommandScope::Workspace,
        HostRequest::Close,
    );
    runtime.binding("global", "normal", &["q"], "panel.close");

    let KeyResolution::Command(id) = runtime.resolve_keys(&["global"], "normal", &["q".into()])
    else {
        panic!("q should resolve to the panel action");
    };
    assert!(matches!(
        runtime.command(&id, &Value::Null).unwrap(),
        CommandOutput::Request(HostRequest::Close)
    ));
    assert!(runtime.resolve_command_line("panel.close").is_err());

    runtime.register_command("panel.close", "dismiss");
    assert_eq!(runtime.resolve_command_line("dismiss").unwrap(), id);
    assert!(runtime.resolve_command_line("panel.close").is_err());
}

#[test]
fn internal_actions_execute_without_a_command_line_entry() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "actions.w",
            r#"
register-action "internal.move" 'workspace "Move selection"
  lambda : argument
    string-append "" "moved"
configure
  aliases
    "step" "internal.move"
register-command "public-move" 'workspace "Move through the command line"
  lambda : argument
    string-append "" "moved publicly"
"#,
        ))
        .unwrap();
    for name in ["internal.move", "step"] {
        assert!(runtime.resolve_command_line(name).is_err());
        assert!(
            matches!(runtime.command(name, &Value::Null).unwrap(), CommandOutput::Value(value) if value == "moved")
        );
    }
    assert_eq!(
        runtime.resolve_command_line("public-move").unwrap(),
        "public-move"
    );
    runtime
        .load(&directory.write(
            "publish.w",
            r#"register-command "internal.move" 'workspace "Publish movement"
  lambda : argument
    string-append "" "published"
"#,
        ))
        .unwrap();
    assert_eq!(
        runtime.resolve_command_line("step").unwrap(),
        "internal.move"
    );
    runtime
        .load(&directory.write(
            "internal.w",
            r#"register-action "internal.move" 'workspace "Internal movement"
  lambda : argument
    string-append "" "private"
"#,
        ))
        .unwrap();
    assert!(runtime.resolve_command_line("step").is_err());
    assert!(
        matches!(runtime.command("step", &Value::Null).unwrap(), CommandOutput::Value(value) if value == "private")
    );
}

struct SourceDirectory(std::path::PathBuf);

impl SourceDirectory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "zess-script-sources-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, source: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, source).unwrap();
        path
    }
}

impl Drop for SourceDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn disk_configuration_resolves_imports_relative_to_its_own_directory() {
    let directory = SourceDirectory::new();
    directory.write("helper.scm", "(provide answer) (define answer 42)");
    let path = directory.write(
        "config.scm",
        "(require \"helper.scm\") (register-event \"answer\" (lambda (_) answer))",
    );
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load(&path).unwrap();
    assert_eq!(runtime.event("answer", &Value::Null).unwrap(), 42);
}

#[test]
fn wisp_load_errors_report_the_original_unicode_source_location() {
    let directory = SourceDirectory::new();
    let path = directory.write(
        "config.w",
        "; 前言\ndefine 界 \"文字\"\nlist 界 : missing-name 1\n",
    );
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let error = runtime.load(&path).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("{}:3:10", path.display())),
        "{message}"
    );
    assert!(error.downcast_ref::<SteelErr>().is_some());
}

#[test]
fn module_callback_errors_retain_the_original_wisp_call_sites() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .register_module_source(
            "failing",
            "; 引言\nprovide fail\ndefine : fail value\n  list \"界\" : error value\n",
            Path::new("plugins/失败.w"),
        )
        .unwrap();
    runtime
        .load(&directory.write(
            "callbacks.w",
            r#"require "failing"
register-event "fail"
  lambda : value
    list : fail "wrong"
"#,
        ))
        .unwrap();
    for error in [
        runtime.event("fail", &Value::Null).unwrap_err(),
        runtime.event_effect("fail", &Value::Null).unwrap_err(),
    ] {
        let message = format!("{error:#}");
        assert!(
            message.contains("plugins/失败.w:4:14"),
            "{message} {:?}",
            error.downcast_ref::<SteelErr>()
        );
        assert!(message.contains("callbacks.w:4:"), "{message}");
        let original = error.downcast_ref::<SteelErr>().unwrap();
        assert!(original.span().is_some());
        assert!(original.stack_trace().is_some());
    }
}

#[test]
fn module_load_errors_report_the_modules_own_source() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .register_module_source(
            "invalid",
            "; 说明\nlist \"界\" : unknown-function 1\n",
            Path::new("plugins/invalid.w"),
        )
        .unwrap();
    let error = runtime
        .load(&directory.write("config.w", "require \"invalid\"\n"))
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("plugins/invalid.w:2:12"), "{message}");
}

#[test]
fn native_call_errors_report_the_original_wisp_call_site() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .load(&directory.write(
            "native.w",
            r#"; 说明
register-event "native-failure"
  lambda : value
    configure
      editor
        mouse "界"
"#,
        ))
        .unwrap();
    let error = runtime.event("native-failure", &Value::Null).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("native.w:4:5"), "{message}");
    assert!(message.contains("mouse must be a boolean"), "{message}");
}

#[test]
fn builtin_plugins_preserve_configuration_bindings_and_initialize_once() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load_builtin_plugins().unwrap();
    assert!(matches!(
        runtime.configuration().bindings.implementation(OUTLINE),
        Some(BindingCommand::OpenOutline)
    ));
    runtime
        .load(&directory.write(
            "builtin-configuration.w",
            r#"
require "zess/keys"
register-mode "custom" "probe"
configure
  keys custom probe
    "x" "outline"
  help
    gutter #t
register-command "outline.extra" 'workspace "An unrelated command"
  lambda : argument
    . "unrelated"
register-event "builtin-bindings"
  lambda : value
    and
      procedure? preview-statusline
      procedure? diff-statusline
      procedure? register-key-scope
      procedure? request-open-buffer
      procedure? outline-handler
      null? : outline-tail "missing" '()
      not : outline-children? '()
      null? : outline-project '() '() : filter-compile : query "plain" ""
      outline-view? : outline-view '() : filter-compile : query "plain" ""
      equal? 7 : outline-state-version : outline-state "source" 7
      hash? ___outline-view-options___
      hash? ___outline-state-options___
      equal? struct:outline-view struct:outline-view
      equal? struct:outline-state struct:outline-state
"#,
        ))
        .unwrap();
    assert_eq!(
        runtime.event("builtin-bindings", &Value::Null).unwrap(),
        true
    );
    assert!(
        matches!(runtime.command("outline", &serde_json::json!({})).unwrap(), CommandOutput::Request(HostRequest::OpenBuffer { kind, .. }) if kind == "outline")
    );
    runtime.load_builtin_plugins().unwrap();
    assert!(matches!(
        runtime.configuration().bindings.implementation(OUTLINE),
        Some(BindingCommand::OpenOutline)
    ));
    assert_eq!(runtime.view_options("help")["gutter"], true);
    assert_eq!(
        runtime.event("builtin-bindings", &Value::Null).unwrap(),
        true
    );
    runtime
        .load(&directory.write(
            "custom-outline.w",
            "register-buffer \"outline\" outline-handler\n",
        ))
        .unwrap();
    assert!(matches!(
        runtime.configuration().bindings.implementation(OUTLINE),
        Some(BindingCommand::Script)
    ));
    runtime.load_builtin_plugins().unwrap();
    assert!(matches!(
        runtime.configuration().bindings.implementation(OUTLINE),
        Some(BindingCommand::Script)
    ));
}

#[test]
fn a_script_command_replaces_the_builtin_outline_command() {
    let directory = SourceDirectory::new();
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime.load_builtin_plugins().unwrap();
    runtime
        .load(&directory.write(
            "outline-command.w",
            r#"
register-command "outline" (list "text") "Custom outline command"
  lambda : argument
    . "custom result"
"#,
        ))
        .unwrap();
    assert!(matches!(
        runtime.configuration().bindings.implementation(OUTLINE),
        Some(BindingCommand::Script)
    ));
    assert!(matches!(
        runtime.command(OUTLINE, &Value::Null).unwrap(),
        CommandOutput::Value(value) if value == "custom result"
    ));
}

#[test]
fn builtin_plugins_load_outside_the_source_checkout() {
    const CHILD: &str = "ZESS_SCRIPT_BUILTIN_SOURCE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
        runtime.load_builtin_plugins().unwrap();
        assert!(runtime.commands().contains(&"outline".to_owned()));
        assert_eq!(
            runtime
                .format_statusline(
                    "default",
                    &zess_plugin::StatusContext {
                        plugin_status: "ready".into(),
                        ..Default::default()
                    }
                )
                .unwrap()
                .center[0]
                .text,
            "ready"
        );
        return;
    }
    let directory = SourceDirectory::new();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::builtin_plugins_load_outside_the_source_checkout",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .current_dir(&directory.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn register_source_pressure(runtime: &mut ScriptRuntime) {
    // Steel collects its source cache after compilation once it exceeds 8 MiB.
    let source = format!(
        ";{}\n(provide pressure-value) (define pressure-value 1)",
        "x".repeat(8 * 1024 * 1024)
    );
    runtime
        .register_module_source("source-pressure", &source, Path::new("pressure.scm"))
        .unwrap();
}

#[test]
fn wisp_callback_locations_survive_engine_source_collection() {
    let directory = SourceDirectory::new();
    let path = directory.write(
        "collected.w",
        r#"require "source-pressure"
register-event "collected"
  lambda : value
    error "failure after source collection"
"#,
    );
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    register_source_pressure(&mut runtime);
    runtime.load(&path).unwrap();
    assert!(runtime.engine.get_source_id(&path).is_none());
    let error = runtime.event("collected", &Value::Null).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("{}:4:5", path.display())),
        "{message}"
    );
    let span = error.downcast_ref::<SteelErr>().unwrap().span().unwrap();
    assert!(
        runtime
            .engine
            .get_source(&span.source_id.unwrap())
            .is_none()
    );
}

#[test]
fn wisp_module_load_locations_survive_engine_source_collection() {
    let directory = SourceDirectory::new();
    let path = directory.write(
        "config.scm",
        "(require \"source-pressure\") (require \"invalid-after-collection\")",
    );
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    register_source_pressure(&mut runtime);
    runtime
        .register_module_source(
            "invalid-after-collection",
            "; 注释\nlist \"界\" : define\n",
            Path::new("plugins/collected.w"),
        )
        .unwrap();
    let error = runtime.load(&path).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        runtime
            .engine
            .get_source_id(Path::new("invalid-after-collection"))
            .is_none(),
        "{message}"
    );
    assert!(message.contains("plugins/collected.w:2:12"), "{message}");
}

#[test]
fn callback_stack_frames_follow_calls_from_the_failure_outward() {
    let directory = SourceDirectory::new();
    let path = directory.write(
        "outer.w",
        r#"require "middle"
register-event "stack-order"
  lambda : value
    list : middle value
"#,
    );
    let mut runtime = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    runtime
        .register_module_source(
            "inner",
            "provide inner\ndefine : inner value\n  error \"inner failure\"\n",
            Path::new("plugins/inner.w"),
        )
        .unwrap();
    runtime
        .register_module_source(
            "middle",
            "require \"inner\"\nprovide middle\ndefine : middle value\n  list : inner value\n",
            Path::new("plugins/middle.w"),
        )
        .unwrap();
    runtime.load(&path).unwrap();
    let error = runtime.event("stack-order", &Value::Null).unwrap_err();
    let message = format!("{error:#}");
    let inner = message
        .find("plugins/inner.w:")
        .unwrap_or_else(|| panic!("{message}"));
    let middle = message
        .find("plugins/middle.w:")
        .unwrap_or_else(|| panic!("{message}"));
    let outer = message
        .find(&format!("{}:", path.display()))
        .unwrap_or_else(|| panic!("{message}"));
    assert!(inner < middle && middle < outer, "{message}");
}
