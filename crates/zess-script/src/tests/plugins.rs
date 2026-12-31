use super::{ScriptHost, SourceDirectory, input};
use crate::*;
use serde_json::json;

fn configured(source: &str) -> ScriptRuntime {
    let mut scripts = ScriptRuntime::new(|_, _| panic!("unexpected host call")).unwrap();
    scripts.engine.run(source.to_owned()).unwrap();
    scripts.finish_configuration().unwrap();
    scripts
}

#[test]
fn plugin_members_require_their_issued_identity_and_survive_collection() {
    let mut scripts = ScriptRuntime::new(|_, _| Value::Null).unwrap();
    let native = scripts.register_plugin("math").unwrap();
    scripts
        .register_api(
            &native,
            "double",
            Rc::new(|argument| Ok(json!(2 * argument.as_i64().unwrap()))),
        )
        .unwrap();
    scripts.engine.run(r#"
        (register-plugin "notes"
          (lambda (plugin)
            (register-api plugin "scale" (lambda (x) (api-call "math@double" (+ x 1))))
            (register-command plugin "send" 'workspace "Send" (lambda (_) (api-call "notes@scale" 2)))))
        (#%gc-collect)
    "#).unwrap();
    for invalid in [
        r#"(register-plugin "notes" (lambda (plugin) null))"#,
        r#"(register-api "notes@scale" (lambda (_) 0))"#,
        r#"(register-api "notes" "scale" (lambda (_) 0))"#,
        r#"(register-command "notes@send" 'workspace (lambda (_) 0))"#,
        r#"(register-event "notes@sent" (lambda (_) 0))"#,
        r#"(publish "notes" "sent" 1)"#,
        r#"(plugin-state "notes" 'data 1)"#,
    ] {
        assert!(scripts.engine.run(invalid).is_err(), "{invalid}");
    }
    scripts.finish_configuration().unwrap();
    assert_eq!(scripts.api::<_, isize>("notes@scale", 8).unwrap(), 18);
    assert_eq!(
        scripts.resolve_command_line("notes@send").unwrap(),
        "notes@send"
    );
    assert!(
        matches!(scripts.command("notes@send", &Value::Null).unwrap(), CommandOutput::Value(value) if value == 6)
    );
}

#[test]
fn failed_transactions_release_the_writer_and_discard_all_effects() {
    let mut scripts = configured(
        r#"
        (register-plugin "counter"
          (lambda (plugin)
            (register-api plugin "update"
              (lambda (action)
                (plugin-transaction plugin
                  (lambda (tx)
                    (transaction-set! tx 'counter 1)
                    (publish plugin "changed" 1)
                    (cond
                      ((equal? action "throw") (error "rejected"))
                      ((equal? action "invalid") (transaction-set! tx 'other (lambda () 0)))
                      ((equal? action "nested") (plugin-transaction plugin (lambda (_) 7)))
                      ((equal? action "host") (host-call "write" 1))
                      ((equal? action "legacy") (session-set! "counter" 1))
                      (else (transaction-get tx 'counter 0)))))))
            (register-api plugin "read" (lambda (_) (plugin-state plugin 'counter 0)))))
        (subscribe-event "counter@changed" (lambda (value) (session-set! "observed" value)))
        (register-event "read" (lambda (_) (session-get "observed" 0)))
    "#,
    );
    for failure in ["throw", "invalid", "nested", "host", "legacy"] {
        assert!(
            scripts
                .api::<_, isize>("counter@update", failure.to_owned())
                .is_err()
        );
        assert_eq!(scripts.api::<_, isize>("counter@read", false).unwrap(), 0);
        assert_eq!(scripts.event("read", &Value::Null).unwrap(), 0);
        assert_eq!(scripts.state_revision(), 0);
    }
    assert_eq!(
        scripts
            .api::<_, isize>("counter@update", "ok".to_owned())
            .unwrap(),
        1
    );
    assert_eq!(scripts.event("read", &Value::Null).unwrap(), 1);
    assert_eq!(scripts.plugin_revision("counter"), Some(1));
}

#[test]
fn publication_follows_commit_and_idempotent_receipts_survive_reload() {
    let source = r#"
        (register-plugin "orders"
          (lambda (plugin)
            (register-api plugin "read" (lambda (_) (plugin-state plugin 'count 0)))
            (register-api plugin "submit"
              (lambda (request)
                (let ((id (car request)) (payload (cadr request)))
                  (plugin-transaction plugin id (obj 'body payload)
                    (lambda (tx)
                      (let ((next (+ 1 (transaction-get tx 'count 0))))
                        (transaction-set! tx 'count next)
                        (publish plugin "submitted" id)
                        (if (equal? payload "invalid") (lambda (_) next) next)))))))))
        (subscribe-event "orders@submitted" (lambda (_) (error "subscriber failed")))
        (subscribe-event "orders@submitted"
          (lambda (key)
            (session-set! "events" (cons (list key (api-call "orders@read" #f)) (session-get "events" '())))))
        (register-event "read" (lambda (_) (session-get "events" '())))
    "#;
    let submit = |runtime: &mut ScriptRuntime, id: &str, text: &str| {
        runtime.api::<_, isize>("orders@submit", Json(json!([id, text])))
    };
    let mut scripts = configured(source);
    scripts.engine.run("(#%gc-collect)").unwrap();
    assert!(submit(&mut scripts, "count", "invalid").is_err());
    assert_eq!(submit(&mut scripts, "count", "a").unwrap(), 1);
    assert_eq!(
        scripts.event("read", &Value::Null).unwrap(),
        json!([["count", 1]])
    );
    assert_eq!(scripts.take_event_errors().len(), 1);

    let mut reloaded = configured(source);
    reloaded.take_session_values(&mut scripts);
    drop(scripts);
    reloaded.engine.run("(#%gc-collect)").unwrap();
    assert_eq!(submit(&mut reloaded, "count", "a").unwrap(), 1);
    assert!(submit(&mut reloaded, "count", "b").is_err());
    assert_eq!(reloaded.state_revision(), 1);
    assert_eq!(submit(&mut reloaded, "next", "b").unwrap(), 2);
    assert_eq!(
        reloaded.event("read", &Value::Null).unwrap(),
        json!([["next", 2], ["count", 1]])
    );
    assert_eq!(reloaded.take_event_errors().len(), 1);
}

#[test]
fn reload_restores_plugin_buffer_data_per_view_and_discards_live_handles() {
    let directory = SourceDirectory::new();
    let source = directory.write(
        "notes.w",
        r#"
require "zess/buffer"
require "zess/ui"
register-plugin "notes"
  lambda : plugin
    register-buffer plugin "list"
      lambda : input
        let*
          : shared : buffer-input-state input
            local : buffer-input-view input
            memory : buffer-input-memory input
            count : if (integer? shared) (+ shared 1) 1
            visits : if (integer? local) (+ local 1) 1
            cached : if (procedure? memory) (memory) 0
          buffer-result count visits (lambda () (+ cached 1))
            buffer-output
              buffer-display "Notes" ""
                list : display-row "value" (to-string (list count visits cached)) "" 0
                . #f ""
              . #f
              if (equal? (input-event input) "refresh")
                list : request-message "should not appear"
                . '()
"#,
    );
    let identities = IdentityRegistry::default();
    let load = || {
        let mut runtime =
            ScriptRuntime::with_identities(|_, _| Value::Null, identities.clone()).unwrap();
        runtime.load(&source).unwrap();
        runtime.finish_configuration().unwrap();
        runtime
    };
    let display = |runtime: &mut ScriptRuntime, view, event| {
        let output = runtime.dispatch("notes@list", &input(view, event), &mut ScriptHost)?;
        Ok::<_, anyhow::Error>(output.display.unwrap().rows[0].text.clone())
    };
    let mut runtime = load();
    assert_eq!(display(&mut runtime, 1, "init").unwrap(), "(1 1 0)");
    assert_eq!(display(&mut runtime, 2, "init").unwrap(), "(2 1 0)");
    assert_eq!(display(&mut runtime, 1, "render").unwrap(), "(3 2 1)");
    assert!(display(&mut runtime, 1, "refresh").is_err());

    let mut reloaded = load();
    reloaded.take_session_values(&mut runtime);
    drop(runtime);
    reloaded.engine.run("(#%gc-collect)").unwrap();
    assert_eq!(display(&mut reloaded, 1, "render").unwrap(), "(4 3 0)");
    assert_eq!(display(&mut reloaded, 2, "render").unwrap(), "(5 2 0)");
}
