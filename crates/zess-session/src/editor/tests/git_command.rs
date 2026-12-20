use super::*;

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
