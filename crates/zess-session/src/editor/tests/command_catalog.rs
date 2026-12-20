use super::*;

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
