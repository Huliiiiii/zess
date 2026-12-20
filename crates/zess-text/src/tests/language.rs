use super::*;

#[test]
fn wisp_files_highlight_special_forms_strings_and_comments() {
    let mut buffer = TextBuffer::new_with_path(
        "\ndefine : greet name\n  string-append \"hello\" name ; comment\n",
        Path::new("plugin.w"),
    );
    wait_for_highlight_refresh(&mut buffer);
    let frame = buffer.render(1, 80, 4, false);
    for (fragment, style) in [
        ("define", "keyword"),
        ("\"hello\"", "string"),
        ("; comment", "comment"),
    ] {
        assert_eq!(styled_text(&frame, style), fragment);
    }
}

#[test]
fn language_indentation_applies_to_tab_and_selected_lines() {
    let mut buffer = TextBuffer::new_with_path("x", Path::new("example.w"));
    buffer.execute_command(1, "insert").unwrap();
    buffer.execute_command(1, "insert-tab").unwrap();
    assert_eq!(buffer.text(), "  x");
    buffer.execute_command(1, "escape").unwrap();
    buffer.execute_command(1, "indent").unwrap();
    assert_eq!(buffer.text(), "    x");
    buffer.execute_command(1, "unindent").unwrap();
    assert_eq!(buffer.text(), "  x");
}

#[test]
fn scheme_and_wisp_files_use_two_space_indentation() {
    for path in [
        "example.scm",
        "example.ss",
        "example.sld",
        "example.w",
        "example.wisp",
    ] {
        let mut buffer = TextBuffer::new_with_path("\tx", Path::new(path));
        assert_eq!(
            buffer.language_id(),
            Some(if path.ends_with('w') || path.ends_with("wisp") {
                "wisp"
            } else {
                "scheme"
            })
        );
        assert_eq!(rendered_text(&buffer.render(1, 10, 1, false)), "  x");
        buffer.execute_command(1, "unindent").unwrap();
        assert_eq!(buffer.text(), "x");
        buffer.execute_command(1, "count-2").unwrap();
        buffer.execute_command(1, "indent").unwrap();
        assert_eq!(buffer.text(), "    x");
    }
}

#[test]
fn explicit_language_controls_indentation_after_file_detection() {
    let mut buffer = TextBuffer::new_with_path("x", Path::new("example.rs"));
    buffer.set_language(Some("scheme")).unwrap();
    buffer.execute_command(1, "indent").unwrap();
    assert_eq!(buffer.text(), "  x");
    buffer.set_language(None).unwrap();
    buffer.execute_command(1, "indent").unwrap();
    assert_eq!(buffer.text(), "    x");
}

#[test]
fn plain_text_has_no_language_features() {
    for path in [None, Some(Path::new("notes.txt"))] {
        let mut buffer = path.map_or_else(
            || TextBuffer::new("\nfn alpha() {}\n"),
            |path| TextBuffer::new_with_path("\nfn alpha() {}\n", path),
        );
        let frame = buffer.render(1, 40, 3, false);
        assert_eq!(rendered_text(&frame), "\nfn alpha() {}\n");
        assert!(
            frame
                .rows
                .iter()
                .flat_map(|row| &row.spans)
                .all(|span| span.style.is_empty())
        );
        assert_eq!(buffer.language_id(), None);
        assert!(buffer.outline().is_empty());
        assert!(buffer.language.is_none());
    }
}

#[test]
fn rust_indentation_works_before_the_first_render() {
    let mut buffer = TextBuffer::new_with_path("fn main() {", Path::new("first.rs"));
    buffer.execute(1, TextCommand::AppendLineEnd).unwrap();
    buffer.execute(1, TextCommand::InsertNewline).unwrap();
    assert_eq!(buffer.text(), "fn main() {\n    ");
    buffer.input_text(1, "}").unwrap();
    buffer.execute(1, TextCommand::Escape).unwrap();
    assert_eq!(buffer.text(), "fn main() {\n}");
    let outline = buffer.outline();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].name, "main");
    assert_eq!(
        rendered_text(&buffer.render(1, 40, 2, false)),
        "fn main() {\n}"
    );
}

#[test]
fn inserting_newlines_continues_full_line_comments_at_each_cursor() {
    let source = concat!(
        "fn demo() {\n",
        "\t/// naïve docs\n",
        "\tlet value = r#\"\n",
        "\t// literal\n",
        "\t\"#;\n",
        "\tfn nested() {} // trailing\n",
        "\t// leading\n",
        "}\n",
    );
    let mut buffer = TextBuffer::new_with_path(source, Path::new("comments.rs"));
    buffer.execute(1, TextCommand::Insert).unwrap();
    let cursors = [" docs", " literal", " trailing", "// leading"]
        .into_iter()
        .map(|suffix| Range::point(source[..source.find(suffix).unwrap()].chars().count()))
        .collect();
    buffer.views.get_mut(&1).unwrap().selection = Selection::new(cursors, 0);

    buffer.execute(1, TextCommand::InsertNewline).unwrap();
    buffer.input_text(1, "x").unwrap();

    assert_eq!(
        buffer.text(),
        concat!(
            "fn demo() {\n",
            "\t/// naïve\n",
            "\t/// x docs\n",
            "\tlet value = r#\"\n",
            "\t//\n",
            "\tx literal\n",
            "\t\"#;\n",
            "\tfn nested() {} //\n",
            "\tx trailing\n",
            "\t\n",
            "\tx// leading\n",
            "}\n",
        ),
    );
}

#[test]
fn inserting_newlines_reuses_the_configured_token_on_empty_comment_lines() {
    let mut buffer = TextBuffer::new_with_path("  ;\r\n", Path::new("comments.wisp"));
    buffer.execute(1, TextCommand::AppendLineEnd).unwrap();
    buffer.execute(1, TextCommand::InsertNewline).unwrap();
    buffer.input_text(1, "x").unwrap();

    assert_eq!(buffer.text(), "  ;\r\n  ; x\r\n");
}

#[test]
fn rust_buffers_keep_their_highlights_and_outlines_independent() {
    let mut first = TextBuffer::new_with_path("\nfn alpha() {}\n", Path::new("first.rs"));
    let mut second = TextBuffer::new_with_path("\nstruct Beta;\n", Path::new("second.rs"));
    wait_for_highlight_refresh(&mut first);
    wait_for_highlight_refresh(&mut second);
    assert_eq!(
        styled_text(&first.render(1, 40, 3, false), "keyword.function"),
        "fn"
    );
    assert_eq!(
        styled_text(&second.render(1, 40, 3, false), "keyword.storage.type"),
        "struct"
    );
    assert_eq!(first.outline()[0].name, "alpha");
    assert_eq!(second.outline()[0].name, "Beta");

    first.set_readonly(true);
    first.replace_readonly("\nfn changed() {}\n").unwrap();
    assert_eq!(first.outline()[0].name, "changed");
    assert_eq!(
        styled_text(&first.render(1, 40, 3, false), "keyword.function"),
        "fn"
    );
    assert_eq!(second.outline()[0].name, "Beta");
    assert_eq!(
        styled_text(&second.render(1, 40, 3, false), "keyword.storage.type"),
        "struct"
    );
}

#[test]
fn wisp_buffers_keep_their_highlights_independent_after_updates() {
    let mut first =
        TextBuffer::new_with_path("\ndefine : alpha\n  \"one\"\n", Path::new("first.w"));
    let mut second =
        TextBuffer::new_with_path("\ndefine : beta\n  #t ; keep\n", Path::new("second.w"));
    wait_for_highlight_refresh(&mut first);
    wait_for_highlight_refresh(&mut second);
    assert_eq!(
        styled_text(&first.render(1, 40, 4, false), "string"),
        "\"one\""
    );
    assert_eq!(
        styled_text(&second.render(1, 40, 4, false), "comment"),
        "; keep"
    );

    first.set_readonly(true);
    first
        .replace_readonly("\nlambda : x\n  \"changed\"\n")
        .unwrap();
    wait_for_highlight_refresh(&mut first);
    assert_eq!(
        styled_text(&first.render(1, 40, 4, false), "string"),
        "\"changed\""
    );
    let frame = second.render(1, 40, 4, false);
    assert_eq!(styled_text(&frame, "comment"), "; keep");
    assert_eq!(styled_text(&frame, "constant"), "#t");
}

#[test]
fn explicit_languages_override_file_name_detection() {
    let mut buffer =
        TextBuffer::new_with_path("\ndefine : alpha\n  \"one\"\n", Path::new("preview.rs"));
    assert_eq!(buffer.language_id(), Some("rust"));
    buffer.set_language(Some("wisp")).unwrap();
    assert_eq!(buffer.language_id(), Some("wisp"));
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "keyword"),
        "define"
    );
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "string"),
        "\"one\""
    );
    buffer.set_language(None).unwrap();
    assert_eq!(buffer.language_id(), None);
    assert!(buffer.outline().is_empty());
    assert!(
        buffer
            .render(1, 40, 4, false)
            .rows
            .iter()
            .flat_map(|row| &row.spans)
            .all(|span| span.style.is_empty())
    );
    buffer.set_language(Some("rust")).unwrap();
    assert!(buffer.set_language(Some("unknown-language")).is_err());
    assert_eq!(buffer.language_id(), Some("rust"));
}

#[test]
fn rust_syntax_follows_edits_undo_and_redo() {
    let mut buffer = TextBuffer::new_with_path("\nfn original() {}\n", Path::new("history.rs"));
    assert_eq!(buffer.outline()[0].name, "original");
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    buffer.execute(1, TextCommand::Change).unwrap();
    for ch in "\nstruct Updated;\n".chars() {
        if ch == '\n' {
            buffer.execute(1, TextCommand::InsertNewline).unwrap();
        } else {
            buffer.input_text(1, &ch.to_string()).unwrap();
        }
    }
    buffer.execute(1, TextCommand::Escape).unwrap();
    assert_eq!(buffer.outline()[0].name, "Updated");
    assert_eq!(
        styled_text(&buffer.render(1, 40, 3, false), "keyword.storage.type"),
        "struct"
    );
    buffer.execute(1, TextCommand::Undo).unwrap();
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();
    assert_eq!(buffer.outline()[0].name, "original");
    assert_eq!(
        styled_text(&buffer.render(1, 40, 3, false), "keyword.function"),
        "fn"
    );
    buffer.execute(1, TextCommand::Redo).unwrap();
    assert_eq!(buffer.outline()[0].name, "Updated");
    assert_eq!(
        styled_text(&buffer.render(1, 40, 3, false), "keyword.storage.type"),
        "struct"
    );
}

#[test]
fn wisp_highlights_follow_edits_undo_and_redo() {
    let mut buffer =
        TextBuffer::new_with_path("\ndefine : alpha\n  \"one\"\n", Path::new("history.wisp"));
    assert_eq!(buffer.language_id(), Some("wisp"));
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "string"),
        "\"one\""
    );
    buffer.execute(1, TextCommand::SelectAll).unwrap();
    buffer.execute(1, TextCommand::Change).unwrap();
    for ch in "\nlambda : x\n  #t ; changed\n".chars() {
        if ch == '\n' {
            buffer.execute(1, TextCommand::InsertNewline).unwrap();
        } else {
            buffer.input_text(1, &ch.to_string()).unwrap();
        }
    }
    buffer.execute(1, TextCommand::Escape).unwrap();
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "comment"),
        "; changed"
    );
    buffer.execute(1, TextCommand::Undo).unwrap();
    buffer.execute(1, TextCommand::GotoFileStart).unwrap();
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "string"),
        "\"one\""
    );
    assert_eq!(styled_text(&buffer.render(1, 40, 4, false), "comment"), "");
    buffer.execute(1, TextCommand::Redo).unwrap();
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 4, false), "comment"),
        "; changed"
    );
    assert_eq!(styled_text(&buffer.render(1, 40, 4, false), "string"), "");
}

#[test]
fn saving_with_another_extension_updates_the_detected_language() {
    let directory = tempfile::tempdir().unwrap();
    let mut buffer = TextBuffer::new("\nfn original() {}\n");
    buffer
        .save(Some(&directory.path().join("original.rs")))
        .unwrap();
    assert_eq!(buffer.language_id(), Some("rust"));
    assert_eq!(buffer.outline()[0].name, "original");
    buffer
        .save(Some(&directory.path().join("changed.w")))
        .unwrap();
    assert_eq!(buffer.language_id(), Some("wisp"));
    assert!(buffer.outline().is_empty());
}

#[test]
fn saving_preserves_an_explicit_language_choice() {
    let directory = tempfile::tempdir().unwrap();
    let mut buffer = TextBuffer::new("\ndefine : alpha\n");
    buffer.set_language(Some("wisp")).unwrap();
    buffer
        .save(Some(&directory.path().join("preview.rs")))
        .unwrap();
    assert_eq!(buffer.language_id(), Some("wisp"));
    buffer.set_language(None).unwrap();
    buffer
        .save(Some(&directory.path().join("plain.rs")))
        .unwrap();
    assert_eq!(buffer.language_id(), None);
    assert!(buffer.outline().is_empty());
}

#[cfg(unix)]
#[test]
fn reloading_updates_the_outline_and_highlights() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("reload.rs");
    fs::write(&path, "\nfn original() {}\n").unwrap();
    let mut buffer = TextBuffer::open(&path).unwrap();
    assert_eq!(buffer.outline()[0].name, "original");
    fs::write(&path, "\nstruct Updated;\n").unwrap();
    buffer.reload(1).unwrap();
    assert_eq!(buffer.outline()[0].name, "Updated");
    assert_eq!(
        styled_text(&buffer.render(1, 40, 3, false), "keyword.storage.type"),
        "struct"
    );
}

#[test]
fn scrolling_into_a_multiline_comment_preserves_its_highlight() {
    let mut buffer =
        TextBuffer::new_with_path("/*\none\ntwo\nthree\n*/\n", Path::new("comment.rs"));
    wait_for_highlight_refresh(&mut buffer);
    buffer.render(1, 40, 2, false);
    buffer.scroll_view(1, 0, 2);
    let frame = buffer.render(1, 40, 2, false);
    assert_eq!(rendered_text(&frame), "two\nthree");
    assert_eq!(styled_text(&frame, "comment.block"), "twothree");
}

#[test]
fn rust_highlighting_and_outline_use_the_runtime() {
    let mut buffer = TextBuffer::new_with_path("\nfn example() {}\n", Path::new("example.rs"));
    wait_for_highlight_refresh(&mut buffer);
    assert_eq!(
        styled_text(&buffer.render(1, 40, 3, false), "keyword.function"),
        "fn"
    );
    assert!(buffer.has_outline());
    let outline = buffer.outline();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].name, "example");
    assert_eq!(outline[0].kind, "function_item");
}

#[test]
fn syntax_object_motions_apply_the_count_to_each_selection_and_extend_in_select_mode() {
    let source = "\nfn one() {}\n\nfn two() {}\n\nfn three() {}\n\nfn four() {}\n\n";
    let mut buffer = TextBuffer::new_with_path(source, Path::new("motional.rs"));
    let first = 0;
    let second = source.find("\n\nfn three").unwrap() + 1;
    buffer
        .restore_view(
            1,
            &[
                zess_protocol::TextRange {
                    anchor: first,
                    head: first,
                },
                zess_protocol::TextRange {
                    anchor: second,
                    head: second,
                },
            ],
            1,
            "normal",
            0,
            0,
        )
        .unwrap();
    buffer.push_command_count(1, 2);
    let effect = buffer.execute_command(1, "goto-next-function").unwrap();
    assert_eq!(effect.message, None);
    assert_eq!(buffer.view(1).command_count().value(), None);
    let selection = buffer.view(1).selection();
    let fragments = selection
        .fragments(buffer.rope.slice(..))
        .collect::<Vec<_>>();
    assert_eq!(fragments, ["fn two() {}", "fn four() {}"]);
    assert_eq!(selection.primary_index(), 1);

    buffer.goto_line(1, 8);
    buffer.execute(1, TextCommand::SelectMode).unwrap();
    let anchor = buffer.view(1).selection().primary().anchor;
    buffer.execute_command(1, "goto-previous-function").unwrap();
    assert_eq!(
        buffer.view(1).selection().primary(),
        Range::new(anchor, source.find("fn four()").unwrap())
    );

    let selection = buffer.view(1).selection().clone();
    let effect = buffer.execute_command(1, "goto-next-xml-element").unwrap();
    assert_eq!(effect.message, None);
    assert_eq!(buffer.view(1).selection(), &selection);
}

#[test]
fn missing_runtime_keeps_text_editable() {
    if std::env::var_os("ZESS_TEST_MISSING_RUNTIME").is_some() {
        let mut buffer = TextBuffer::new_with_path("\nfn original() {}\n", Path::new("missing.rs"));
        wait_for_highlight_refresh(&mut buffer);
        let frame = buffer.render(1, 40, 3, false);
        assert_eq!(rendered_text(&frame), "\nfn original() {}\n");
        assert!(
            frame
                .rows
                .iter()
                .flat_map(|row| &row.spans)
                .all(|span| span.style.is_empty())
        );
        assert!(buffer.syntax_error().is_some());
        assert!(buffer.outline().is_empty());
        let effect = buffer.execute_command(1, "goto-next-function").unwrap();
        assert!(
            effect
                .message
                .unwrap()
                .contains(&buffer.syntax_error().unwrap().to_string())
        );
        buffer.execute(1, TextCommand::Insert).unwrap();
        for ch in "hello".chars() {
            buffer.input_text(1, &ch.to_string()).unwrap();
        }
        buffer.execute(1, TextCommand::Escape).unwrap();
        assert_eq!(buffer.text(), "hello\nfn original() {}\n");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::missing_runtime_keeps_text_editable",
            "--nocapture",
        ])
        .env("ZESS_TEST_MISSING_RUNTIME", "1")
        .env("ZESS_RUNTIME", &runtime)
        .env("HELIX_RUNTIME", runtime::initialize(None).unwrap())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!runtime.exists());
}
