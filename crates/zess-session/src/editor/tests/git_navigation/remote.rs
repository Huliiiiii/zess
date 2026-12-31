use super::*;
use zess_protocol::{CommandAction, CommandOutcome, CommandTarget, resource::PageCommandInput};

fn clone_repository() -> (Fixture, Fixture) {
    let (remote, _) = repository();
    git(&remote, &["branch", "-M", "main"]);
    let local = Fixture::new();
    git(&local, &["clone", remote.0.to_str().unwrap(), "."]);
    (local, remote)
}

#[test]
fn fetching_all_updates_every_tracking_branch_without_changing_the_worktree() {
    let (local, remote) = clone_repository();
    git(
        &local,
        &["remote", "add", "second", remote.0.to_str().unwrap()],
    );
    git(&remote, &["commit", "-am", "remote edit"]);
    let mut session = local.session(&[]);

    input_command(&mut session, "git fetch --all");
    wait_until(&mut session, |session| {
        session.client_state.git_command.is_none()
    });

    let head = git(&remote, &["rev-parse", "HEAD"]);
    for branch in ["origin/main", "second/main"] {
        assert_eq!(git(&local, &["rev-parse", branch]), head);
    }
    assert_eq!(
        fs::read_to_string(local.0.join("note.txt")).unwrap(),
        "historical\n"
    );
}

#[test]
fn pulling_fast_forwards_the_requested_branch_and_updates_the_worktree() {
    let (local, remote) = clone_repository();
    git(&remote, &["commit", "-am", "remote edit"]);
    git(&local, &["remote", "rename", "origin", "source"]);
    git(&local, &["branch", "--unset-upstream"]);
    let mut session = local.session(&[]);
    let view_id = session.client_state.focus;
    let action = CommandAction::Request {
        target: CommandTarget::View {
            view_id,
            buffer_id: session.client_state.views[&view_id].location.buffer,
        },
        request: HostRequest::Action {
            name: "git".into(),
            argument: json!({"argument": "pull --ff-only source main"}),
        },
    };

    assert_eq!(session.begin_operation("pull", &action), None);
    wait_until(&mut session, |session| {
        !session.client_state.pending_operations.contains("pull")
    });
    assert!(
        matches!(session.take_operation_completions().as_slice(), [(id, CommandOutcome::Message { .. })] if id == "pull")
    );
    assert_eq!(
        git(&local, &["rev-parse", "HEAD"]),
        git(&remote, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        fs::read_to_string(local.0.join("note.txt")).unwrap(),
        "working\n"
    );
}

#[test]
fn a_default_pull_refuses_to_merge_diverged_branches() {
    let (local, remote) = clone_repository();
    git(&local, &["config", "user.name", "Zess Tests"]);
    git(&local, &["config", "user.email", "zess@example.invalid"]);
    git(&remote, &["commit", "-am", "remote edit"]);
    git(&local, &["commit", "--allow-empty", "-m", "local edit"]);
    git(&local, &["config", "pull.ff", "true"]);
    git(&local, &["config", "pull.rebase", "false"]);
    let local_head = git(&local, &["rev-parse", "HEAD"]);
    let mut session = local.session(&[]);

    session.command("git pull").unwrap();
    wait_until(&mut session, |session| {
        session.client_state.git_command.is_none()
    });

    assert!(!session.client_state.status.errors.is_empty());
    assert_eq!(git(&local, &["rev-parse", "HEAD"]), local_head);
    assert_eq!(
        git(&local, &["rev-parse", "origin/main"]),
        git(&remote, &["rev-parse", "HEAD"])
    );
}

fn repository_with_push_target() -> (Fixture, Fixture) {
    let (local, _) = repository();
    git(&local, &["branch", "-M", "main"]);
    let remote = Fixture::new();
    git(&remote, &["init", "--bare"]);
    git(
        &local,
        &["remote", "add", "origin", remote.0.to_str().unwrap()],
    );
    (local, remote)
}

#[test]
fn a_script_bound_to_a_key_pushes_and_sets_the_upstream_after_confirmation() {
    let (local, remote) = repository_with_push_target();
    let config = local.write(
        "config.w",
        r#"require "zess/ui"
register-command "publish-main" 'workspace "Push main"
  lambda : argument
    request-action "git" : obj 'argument "push -u origin main"
configure
  keys confirmation prompt
    "Enter" #f
    "v" "prompt.submit"
  keys text (normal select)
    "X" "publish-main"
"#,
    );
    let mut session = Session::new(local.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);

    session.input_result("X").unwrap();
    session.input("Enter");
    assert_eq!(prompt_text(&mut session), "Run git push -u origin main?");
    assert!(session.client_state.git_command.is_none());
    session.input_result("v").unwrap();
    assert!(session.client_state.git_command.is_some());
    wait_until(&mut session, |session| {
        session.client_state.git_command.is_none()
    });
    assert!(
        session.client_state.status.errors.is_empty(),
        "{}",
        session.client_state.status
    );

    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        git(&local, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(&local, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/main"
    );
}

#[test]
fn a_plugin_request_batch_cannot_confirm_its_own_push() {
    let local = Fixture::new();
    let config = local.write(
        "config.w",
        r#"require "zess/buffer"
require "zess/ui"
register-buffer "publish-view"
  lambda : input
    buffer-result null null null
      buffer-output
        buffer-display "Publish" "" '() #f ""
        . #f
        if (equal? (input-event input) "publish")
          list
            request-action "git" : obj 'argument "push"
            request-action "prompt.submit" : obj
            request-message "End of batch"
          . '()
register-command "publish-view.open" 'workspace "Open publish view"
  lambda : argument
    request-open-buffer "publish-view" argument
"#,
    );
    let mut session = Session::new(local.0.clone(), &[], Some(config)).unwrap();
    session.command("publish-view.open").unwrap();
    let view = session.client_state.focus;
    session.dispatch(view, "publish", Value::Null).unwrap();
    assert_eq!(session.client_state.status.message, "End of batch");
    assert_eq!(prompt_text(&mut session), "Run git push?");
    assert!(session.client_state.git_command.is_none());
    session.input_result("Esc").unwrap();
}

#[test]
fn a_background_filter_cannot_replace_another_views_push_confirmation() {
    let local = Fixture::new();
    let mut session = local.session(&[]);
    session.command("files").unwrap();
    let background = session.client_state.focus;
    session.command("vsplit").unwrap();
    let view_id = session.client_state.focus;
    assert_ne!(background, view_id);
    let push = CommandAction::Request {
        target: CommandTarget::View {
            view_id,
            buffer_id: session.client_state.views[&view_id].location.buffer,
        },
        request: HostRequest::Action {
            name: "git".into(),
            argument: json!({"argument": "push"}),
        },
    };
    assert_eq!(session.begin_operation("push", &push), None);
    assert!(
        session
            .request(
                background,
                HostRequest::SetMode {
                    mode: "filter".into()
                }
            )
            .is_err()
    );
    assert_eq!(
        session.client_state.views[&background].location.mode,
        ModeId::NORMAL
    );
    assert_eq!(prompt_text(&mut session), "Run git push?");
    session.input_result("Esc").unwrap();
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::Message { .. })] if id == "push"
    ));
}

#[test]
fn a_sidebar_push_waits_for_confirmation_and_completes_the_original_operation() {
    let (local, remote) = repository_with_push_target();
    git(&local, &["config", "push.default", "current"]);
    let mut session = local.session(&[]);
    let subscription_id = 7;
    let (input, revision) = staging::open_git_page(&mut session, subscription_id);
    let push = CommandAction::Invoke {
        document: None,
        target: CommandTarget::Page {
            subscription_id,
            input: PageCommandInput {
                generation: input.generation,
                selection: input.selection,
                item_source_revision: Some(revision),
                register: None,
            },
        },
        name: "git.push".into(),
        argument: json!({}),
    };

    assert_eq!(session.begin_operation("cancel", &push), None);
    assert_eq!(prompt_text(&mut session), "Run git push?");
    assert!(matches!(
        session.begin_operation("duplicate", &push),
        Some(CommandOutcome::Failed { .. })
    ));
    assert_eq!(prompt_text(&mut session), "Run git push?");
    session.input_result("Esc").unwrap();
    assert!(session.snapshot().prompt.is_none());
    assert!(session.client_state.git_command.is_none());
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::Message { .. })] if id == "cancel"
    ));

    assert_eq!(session.begin_operation("push", &push), None);
    session.input_result("Enter").unwrap();
    wait_until(&mut session, |session| {
        !session.client_state.pending_operations.contains("push")
    });
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::Message { .. })] if id == "push"
    ));
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        git(&local, &["rev-parse", "HEAD"])
    );
}

#[test]
fn disabling_push_confirmation_starts_the_command_immediately() {
    let (local, remote) = repository_with_push_target();
    let config = local.write("config.w", "configure\n  action git.push\n    confirm #f\n");
    let mut session = Session::new(local.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);

    input_command(&mut session, "git push --set-upstream origin main");
    assert!(session.snapshot().prompt.is_none());
    assert!(session.client_state.git_command.is_some());
    wait_until(&mut session, |session| {
        session.client_state.git_command.is_none()
    });
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        git(&local, &["rev-parse", "HEAD"])
    );
}

#[test]
fn a_script_invoked_from_the_sidebar_completes_the_fetch_under_the_original_operation_id() {
    let (local, remote) = clone_repository();
    local.write("note.txt", "local edit\n");
    git(&remote, &["commit", "-am", "remote edit"]);
    let config = local.write(
        "config.w",
        r#"require "zess/ui"
register-command "run-git" 'workspace "Run Git"
  lambda : argument
    request-action "git" argument
"#,
    );
    let mut session = Session::new(local.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    let subscription_id = 7;
    let (input, revision) = staging::open_git_page(&mut session, subscription_id);
    let invoke = |argument| CommandAction::Invoke {
        document: None,
        target: CommandTarget::Page {
            subscription_id,
            input: PageCommandInput {
                generation: input.generation,
                selection: input.selection.clone(),
                item_source_revision: Some(revision),
                register: None,
            },
        },
        name: "run-git".into(),
        argument,
    };
    assert!(matches!(
        session.begin_operation("missing-subcommand", &invoke(json!({}))),
        Some(CommandOutcome::Failed { .. })
    ));

    let fetch = invoke(json!({"argument": "fetch origin"}));
    let previous = session.snapshot().status.message;
    assert_eq!(session.begin_operation("fetch", &fetch), None);
    assert_eq!(
        session.snapshot().status.message,
        "Running git fetch origin"
    );
    session.detach_resources(None, |_| false);
    wait_until(&mut session, |session| {
        !session.client_state.pending_operations.contains("fetch")
    });
    assert!(matches!(
        session.take_operation_completions().as_slice(),
        [(id, CommandOutcome::Message { .. })] if id == "fetch"
    ));
    assert_eq!(session.snapshot().status.message, previous);
    assert_eq!(
        git(&local, &["rev-parse", "origin/main"]),
        git(&remote, &["rev-parse", "HEAD"])
    );
}
