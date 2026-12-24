use super::*;
use zess_plugin::StatusContext;

#[test]
fn modes_have_short_default_labels() {
    let fixture = Fixture::new();
    let mut session = fixture.session(&[]);
    for (mode, label) in [
        ("normal", " NOR "),
        ("insert", " INS "),
        ("select", " SEL "),
        ("filter", " FLT "),
        ("find", " FND "),
        ("block", " BLK "),
        ("line", " LIN "),
        ("range", " RNG "),
        ("custom", " CUS "),
        ("go", " GO "),
    ] {
        let line = session
            .format_client_statusline(
                "default",
                &StatusContext {
                    mode: Some(mode.into()),
                    width: 40,
                    active: true,
                    ..StatusContext::default()
                },
            )
            .unwrap();
        assert_eq!(line.left[0].text, label, "mode {mode}");
    }
}

#[test]
fn configured_labels_override_defaults_and_keep_their_full_length() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    fs::write(
        &config,
        "require \"zess/status\"\nconfigure\n  mode-labels\n    normal \"Editing\"\n    custom \"Custom\"\n",
    )
    .unwrap();
    let mut session = Session::new(fixture.0.clone(), &[], Some(config)).unwrap();
    assert!(session.generation > 0, "{}", session.client_state.status);
    for (mode, label) in [
        ("normal", " Editing "),
        ("custom", " Custom "),
        ("insert", " INS "),
    ] {
        let line = session
            .format_client_statusline(
                "default",
                &StatusContext {
                    mode: Some(mode.into()),
                    width: 40,
                    active: true,
                    ..StatusContext::default()
                },
            )
            .unwrap();
        assert_eq!(line.left[0].text, label, "mode {mode}");
    }
}

#[test]
fn invalid_mode_label_configuration_is_rejected() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config.w");
    for labels in ["normal 42", "insert #f", "42 \"bad\""] {
        fs::write(
            &config,
            format!("require \"zess/status\"\nconfigure\n  mode-labels\n    {labels}\n"),
        )
        .unwrap();
        let session = Session::new(fixture.0.clone(), &[], Some(config.clone())).unwrap();
        assert_eq!(session.generation, 0, "labels {labels}");
    }
}
