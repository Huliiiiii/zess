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

#[test]
fn a_script_bound_to_a_key_can_push_and_set_the_upstream() {
    let (local, _) = repository();
    git(&local, &["branch", "-M", "main"]);
    let remote = Fixture::new();
    git(&remote, &["init", "--bare"]);
    git(
        &local,
        &["remote", "add", "origin", remote.0.to_str().unwrap()],
    );
    let config = local.write(
        "config.w",
        r#"require "zess/ui"
register-command "publish-main" 'workspace "Push main"
  lambda : argument
    request-action "git" : obj 'argument "push -u origin main"
map-modal "text" "X" "publish-main"
"#,
    );
    let mut session = Session::new(local.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);

    session.input_result("X").unwrap();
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
fn a_script_invoked_from_changes_completes_the_fetch_under_the_original_operation_id() {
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
        session.begin_operation("open", &invoke(json!({}))),
        Some(CommandOutcome::ClientRequest { request: HostRequest::Action { name, .. } }) if name == "git"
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

#[test]
fn unsupported_options_and_destructive_refspecs_are_rejected_before_starting_git() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for command in [
        "git fetch --all origin",
        "git fetch --prune",
        "git pull --rebase",
        "git push --force origin main",
        "git push origin +main",
        "git push origin :main",
        "git push origin main:other",
        "git push origin --delete",
    ] {
        assert!(session.command(command).is_err(), "{command}");
    }
}
