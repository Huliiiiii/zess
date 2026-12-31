use std::{env::consts::DLL_EXTENSION, fs, path::PathBuf};

use helix_core::{Rope, Transaction};
use zess_text::{HelixSyntaxProvider, SyntaxProvider, runtime};

#[test]
fn nested_rust_highlights_parameter_references_on_open_and_after_insertion() {
    let rust = option_env!("ZESS_CARGO_RUNTIME")
        .map_or_else(|| runtime::default_directory().unwrap(), PathBuf::from);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let library = PathBuf::from("grammars/rust").with_extension(DLL_EXTENSION);
    fs::create_dir(root.join("grammars")).unwrap();
    fs::copy(rust.join(&library), root.join(library)).unwrap();
    fs::create_dir_all(root.join("queries/rust")).unwrap();
    for query in ["queries/rust/highlights.scm", "queries/rust/locals.scm"] {
        fs::copy(rust.join(query), root.join(query)).unwrap();
    }
    let outer = root.join("queries/rust-format-args-macro");
    fs::create_dir(&outer).unwrap();
    fs::write(
        outer.join("highlights.scm"),
        "(string_literal) @markup.raw.block",
    )
    .unwrap();
    fs::write(
        outer.join("injections.scm"),
        r#"
        ((string_content) @injection.content (#set! injection.language "rust"))
        ((macro_invocation (token_tree) @injection.content)
         (#set! injection.language "rust-format-args-macro")
         (#set! injection.include-children))
    "#,
    )
    .unwrap();
    runtime::initialize(Some(root)).unwrap();

    let code = "fn f(x: i32) { x }";
    let source = format!("code!(\"{code}\");");
    let start = source.find(code).unwrap();
    let text = Rope::from_str(&source);
    for edit in [false, true] {
        let provider = HelixSyntaxProvider::default();
        let language = provider
            .language_for_name("rust-format-args-macro")
            .unwrap();
        let syntax = if edit {
            let empty = Rope::from_str("code!(\"\");");
            let mut syntax = provider.parse(&empty, language).unwrap();
            let insertion =
                Transaction::change(&empty, std::iter::once((start, start, Some(code.into()))));
            provider
                .update(&mut syntax, &empty, &text, insertion.changes())
                .unwrap();
            syntax
        } else {
            provider.parse(&text, language).unwrap()
        };

        let spans = provider.highlights(&syntax, &text, 0..text.len_bytes());
        let scopes = provider.scopes();
        let scope_at = |byte| {
            let (_, id) = spans
                .iter()
                .find(|(range, _)| range.contains(&byte))
                .unwrap();
            scopes[*id].as_str()
        };
        assert_eq!(scope_at(start - 1), "markup.raw.block");
        assert_eq!(scope_at(start), "keyword.function");
        assert_eq!(scope_at(source.rfind('x').unwrap()), "variable.parameter");
    }
}
