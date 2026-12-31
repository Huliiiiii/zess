use super::*;
use zess_plugins::builtin::{GIT_AMEND_NO_EDIT, GIT_PUSH};

#[test]
fn amending_without_an_editor_reuses_the_message_and_commits_only_the_index() {
    let (fixture, path) = repository();
    git(&fixture, &["config", "user.name", "Zess Tests"]);
    git(&fixture, &["config", "user.email", "zess@example.invalid"]);
    git(&fixture, &["config", "commit.gpgsign", "false"]);
    git(&fixture, &["config", "core.hooksPath", "/dev/null"]);
    let mut session = fixture.session(&[]);

    for (command, content) in [
        ("git commit --amend --no-edit", "first"),
        ("git commit --no-edit --amend", "second"),
    ] {
        fs::write(&path, content).unwrap();
        git(&fixture, &["add", "note.txt"]);
        fs::write(&path, "unstaged").unwrap();
        session.command(command).unwrap();
        assert_eq!(prompt_text(&mut session), format!("Run {command}?"));
        assert!(session.client_state.git_command.is_none());
        session.input_result("Enter").unwrap();
        wait_until(&mut session, |session| {
            session.client_state.git_command.is_none()
        });

        assert!(
            session.client_state.status.errors.is_empty(),
            "{}",
            session.client_state.status
        );
        assert_eq!(git(&fixture, &["log", "--format=%B"]), "initial");
        assert_eq!(git(&fixture, &["show", "HEAD:note.txt"]), content);
        assert_eq!(fs::read_to_string(&path).unwrap(), "unstaged");
    }
}

#[test]
fn cancelling_the_amend_shortcut_keeps_head_and_the_index() {
    let (fixture, _) = repository();
    let initial = git(&fixture, &["rev-parse", "HEAD"]);
    git(&fixture, &["add", "note.txt"]);
    let mut session = fixture.session(&[]);
    open_git_sidebar(&mut session);
    settle(&mut session);
    for key in ["space", "g", "X"] {
        session.input_result(key).unwrap();
    }
    assert_eq!(
        prompt_text(&mut session),
        "Run git commit --amend --no-edit?"
    );
    session.input_result("Esc").unwrap();
    assert!(session.client_state.git_command.is_none());
    assert_eq!(git(&fixture, &["rev-parse", "HEAD"]), initial);
    assert_eq!(git(&fixture, &["show", ":note.txt"]), "working");
}

#[test]
fn an_individual_action_overrides_only_its_own_group_confirmation() {
    let (fixture, _) = repository();
    let config = fixture.write(
        "init.w",
        "configure\n  action (git.push git.amend-no-edit)\n    confirm #f\n  action git.push\n    confirm #t\n",
    );
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    session.command("git push").unwrap();
    assert_eq!(prompt_text(&mut session), "Run git push?");
    session.input_result("Esc").unwrap();
    session.command("git commit --no-edit --amend").unwrap();
    assert!(session.snapshot().prompt.is_none());
    assert!(session.client_state.git_command.is_some());
    wait_until(&mut session, |session| {
        session.client_state.git_command.is_none()
    });
}

#[test]
fn an_invalid_action_setting_leaves_the_previous_confirmation_policy_active() {
    let fixture = Fixture::new();
    let config = fixture.write("init.w", "configure\n  action git.push\n    confirm #f\n");
    let mut session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();

    for invalid in [
        "action git.amend\n    confirm #f",
        "action git.push\n    confirm \"false\"",
        "action git.push\n    unknown #f",
    ] {
        fs::write(
            &config,
            format!("configure\n  action git.amend-no-edit\n    confirm #f\n  {invalid}\n"),
        )
        .unwrap();
        assert!(session.command("config-reload").is_err(), "{invalid}");
        assert!(!session.requires_confirmation(GIT_PUSH));
        assert!(session.requires_confirmation(GIT_AMEND_NO_EDIT));
    }
}

#[test]
fn unsupported_options_and_destructive_refspecs_are_rejected_before_starting_git() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for command in [
        "git commit --no-edit",
        "git commit --amend --amend",
        "git commit --amend note.txt",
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
