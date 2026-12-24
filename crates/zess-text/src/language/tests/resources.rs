use std::{
    fs::Metadata,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use zess_platform::{
    DirectoryEntry, FileSystem, HostInfo, NativeFileSystem, Platform, UserDirs, WalkOptions,
};

use crate::{HelixSyntaxProvider, SyntaxProvider, TextBuffer, tests::wait_for_highlight_refresh};

struct ResourceHost;

impl Platform for ResourceHost {
    fn current_exe(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from("injected-host-executable"))
    }
    fn host_info(&self) -> HostInfo {
        unreachable!()
    }
    fn user_dirs(&self) -> anyhow::Result<UserDirs> {
        Ok(UserDirs {
            home: "injected-home".into(),
            config: "injected-config".into(),
            data: "injected-data".into(),
            cache: "injected-cache".into(),
            runtime: None,
        })
    }
    fn current_dir(&self) -> io::Result<PathBuf> {
        unreachable!()
    }
    fn absolute_path(&self, _path: &Path) -> io::Result<PathBuf> {
        unreachable!()
    }
    fn process_id(&self) -> u32 {
        unreachable!()
    }
    fn system_time(&self) -> SystemTime {
        unreachable!()
    }
}

#[derive(Default)]
struct UnavailableResources {
    init: Option<&'static str>,
    init_wisp: Option<&'static str>,
    reads: Mutex<Vec<PathBuf>>,
    canonicalized: Mutex<Vec<PathBuf>>,
}

impl FileSystem for UnavailableResources {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if path.starts_with("injected-config") {
            return Ok(path.to_owned());
        }
        self.canonicalized.lock().unwrap().push(path.to_owned());
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "resource access denied",
        ))
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.reads.lock().unwrap().push(path.to_owned());
        let init = Path::new("injected-config").join("zess/init.w");
        let init_wisp = Path::new("injected-config").join("zess/init.wisp");
        let contents = if path == init {
            self.init
        } else if path == init_wisp {
            self.init_wisp
        } else {
            panic!("unexpected configuration read: {}", path.display());
        };
        contents
            .map(|settings| settings.as_bytes().to_vec())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
    fn open_read(&self, _path: &Path) -> io::Result<Box<dyn Read + Send>> {
        unreachable!()
    }
    fn create_new(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn write(&self, _path: &Path, _bytes: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn save_file(
        &self,
        _path: &Path,
        _previous: Option<(&Path, &[u8])>,
        _bytes: &[u8],
    ) -> io::Result<PathBuf> {
        unreachable!()
    }
    fn append(&self, _path: &Path, _bytes: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn metadata(&self, _path: &Path) -> io::Result<Metadata> {
        unreachable!()
    }
    fn symlink_metadata(&self, _path: &Path) -> io::Result<Metadata> {
        unreachable!()
    }
    fn read_dir(&self, _path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        unreachable!()
    }
    fn walk_directory(&self, _path: &Path, _options: WalkOptions) -> anyhow::Result<Vec<PathBuf>> {
        unreachable!()
    }
    fn create_dir(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn remove_file(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn remove_dir(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn remove_dir_all(&self, _path: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn copy(&self, _from: &Path, _to: &Path) -> io::Result<u64> {
        unreachable!()
    }
    fn read_link(&self, _path: &Path) -> io::Result<PathBuf> {
        unreachable!()
    }
}

#[test]
fn syntax_loading_uses_the_supplied_host_and_reports_its_resource_failure() {
    if std::env::var_os("ZESS_TEST_SYNTAX_RESOURCE_CONTEXT").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "language::tests::resources::syntax_loading_uses_the_supplied_host_and_reports_its_resource_failure"])
            .env("ZESS_TEST_SYNTAX_RESOURCE_CONTEXT", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let filesystem = Arc::new(UnavailableResources::default());
    let provider = Arc::new(HelixSyntaxProvider::with_platform(
        Arc::new(ResourceHost),
        filesystem.clone(),
    ));
    let mut buffer = TextBuffer::new_with_path_and_capabilities(
        "fn main() {}",
        Path::new("source.rs"),
        Arc::new(NativeFileSystem),
        provider,
    );
    assert_eq!(buffer.language_id(), Some("rust"));
    assert!(filesystem.canonicalized.lock().unwrap().is_empty());
    wait_for_highlight_refresh(&mut buffer);
    assert!(!buffer.has_outline());
    let error = buffer.syntax_error().unwrap().as_error();
    assert_eq!(error.to_string(), "resolve Zess executable");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!filesystem.canonicalized.lock().unwrap().is_empty());
    assert!(
        filesystem
            .canonicalized
            .lock()
            .unwrap()
            .iter()
            .all(|path| path == Path::new("injected-host-executable"))
    );
    assert_eq!(
        filesystem.reads.lock().unwrap().as_slice(),
        &[
            PathBuf::from("injected-config/zess/init.w"),
            PathBuf::from("injected-config/zess/init.wisp"),
        ]
    );
    assert_eq!(buffer.text(), "fn main() {}");
}

fn language_provider(settings: &'static str) -> HelixSyntaxProvider {
    HelixSyntaxProvider::with_platform(
        Arc::new(ResourceHost),
        Arc::new(UnavailableResources {
            init: Some(settings),
            ..Default::default()
        }),
    )
}

#[test]
fn language_declarations_merge_nested_fields_and_replace_arrays() {
    let provider = language_provider(
        r#"
configure
  language (rust python)
    indent : options (tab-width #x2)
    auto-format #true

  language rust
    indent : options (unit "\t")
    file-types : array "old-rust"
    file-types : array "custom-rust"
    auto-format #t
    auto-format #f
    comment-tokens : array "//"
    comment-token ";;"

  language-server rust-analyzer
    config : options (files (options (extra #t)))
    config
      options
        files : options (discarded #t)
        files #f
        files : options (threshold 0.25)
"#,
    );
    if let Some(error) = provider.configuration_error() {
        panic!("{error:#}");
    }

    let rust = provider
        .language_for_filename(Path::new("a.custom-rust"))
        .unwrap();
    let rust = provider.config(rust);
    assert_eq!(rust.language_id, "rust");
    assert!(provider.language_for_filename(Path::new("a.rs")).is_none());
    assert!(
        provider
            .language_for_filename(Path::new("a.old-rust"))
            .is_none()
    );
    let indent = rust.indent.as_ref().unwrap();
    assert_eq!((indent.tab_width, indent.unit.as_str()), (2, "\t"));
    assert!(!rust.auto_format);
    assert_eq!(rust.comment_tokens.as_ref().unwrap(), &[";;"]);

    let python = provider.config(provider.language_for_name("python").unwrap());
    let indent = python.indent.as_ref().unwrap();
    assert_eq!((indent.tab_width, indent.unit.as_str()), (2, "    "));
    assert!(python.auto_format);

    let server = provider.language_server("rust-analyzer").unwrap();
    let files = server.config.as_ref().unwrap()["files"]
        .as_object()
        .unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files["watcher"], "server");
    assert_eq!(files["extra"], true);
    assert_eq!(files["threshold"], 0.25);
}

#[test]
fn replacing_server_options_with_a_scalar_discards_inherited_fields() {
    let provider = language_provider(
        r"
configure
  language-server rust-analyzer
    config : options (files #f)
    config : options (files (options (enabled #t)))
",
    );
    let server = provider.language_server("rust-analyzer").unwrap();
    let files = server.config.as_ref().unwrap()["files"]
        .as_object()
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files["enabled"], true);
}

#[test]
fn only_explicit_file_types_change_extension_priority() {
    let provider = language_provider(
        r#"
configure
  language (prolog common-lisp)
    text-width 100

  language common-lisp
    file-types : array "cl"
"#,
    );

    for (file, expected) in [("a.pl", "perl"), ("a.cl", "common-lisp")] {
        let language = provider.language_for_filename(Path::new(file)).unwrap();
        assert_eq!(provider.config(language).language_id, expected);
    }
    for name in ["prolog", "common-lisp"] {
        let language = provider.language_for_name(name).unwrap();
        assert_eq!(provider.config(language).text_width, Some(100));
    }
}

#[test]
fn shared_dependencies_apply_once_before_local_language_settings() {
    let directory = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| {
        let path = directory.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    write(
        "base.w",
        "require \"zess/config\"\nconfigure\n  language rust\n    text-width 80\n",
    );
    write(
        "project.w",
        r#"require "zess/config"
require "base"
configure
  language rust
    text-width 92
    file-types : array "project-rust"
"#,
    );
    write(
        "languages.w",
        "configure\n  language rust\n    text-width 40\n",
    );
    let init = write(
        "init.w",
        r#"configure
  language rust
    file-types : array "local-rust"
require "project" "base"
"#,
    );
    let provider = HelixSyntaxProvider::with_config(
        Arc::new(ResourceHost),
        Arc::new(NativeFileSystem),
        Some(&init),
    );
    let rust = provider.language_for_name("rust").unwrap();
    assert_eq!(
        provider.language_for_filename(Path::new("a.local-rust")),
        Some(rust)
    );
    assert!(
        provider
            .language_for_filename(Path::new("a.project-rust"))
            .is_none()
    );
    assert_eq!(provider.config(rust).text_width, Some(92));
}

#[cfg(unix)]
#[test]
fn linked_init_resolves_file_imports_beside_the_target_and_respects_steel_builtins() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("dotfiles/steel")).unwrap();
    std::fs::create_dir(root.join("steel")).unwrap();
    std::fs::write(
        root.join("steel/option.w"),
        "configure\n  language rust\n    file-types : array \"shadow-rust\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("dotfiles/steel/settings.scm"),
        r#"(require "zess/config") (configure (language rust (text-width 93)))"#,
    )
    .unwrap();
    std::fs::write(
        root.join("dotfiles/init.w"),
        "require \"steel/option\" \"steel/settings.scm\"\n",
    )
    .unwrap();
    let init = root.join("init.w");
    std::os::unix::fs::symlink(root.join("dotfiles/init.w"), &init).unwrap();
    let provider = HelixSyntaxProvider::with_config(
        Arc::new(ResourceHost),
        Arc::new(NativeFileSystem),
        Some(&init),
    );
    let rust = provider.language_for_name("rust").unwrap();
    assert_eq!(
        provider.language_for_filename(Path::new("a.rs")),
        Some(rust)
    );
    assert_eq!(provider.config(rust).text_width, Some(93));
}

#[test]
fn invalid_declarations_discard_all_user_settings() {
    for settings in [
        "when #t\n  configure\n    language rust\n      auto-format #t",
        "configure\n  editor\n    scroll-lines : begin (configure (language rust (text-width 80))) 5",
        "configure\n  language ,languages\n    auto-format #t",
        "configure\n  language rust\n    auto-format enabled",
        "configure\n  language rust\n    file-types : list \"x\"",
        "configure\n  language ()\n    file-types : array \"x\"",
        "configure\n  language (rust (choose-language))\n    auto-format #t",
        "configure\n  language rust\n    \"\" #t",
        "configure\n  language-server rust-analyzer\n    config : options (#t 1)",
        "configure\n  language-server rust-analyzer\n    config : options (1 2)",
        "configure\n  grammar rust\n    source : options (path \"local\") (rev \"git\")",
        "configure\n  use-grammars\n    only : array \"rust\"\n    except : array \"python\"",
        "configure\n  use-grammars\n    only \"rust\"",
        "configure\n  use-grammars\n    except : array 42",
    ] {
        let provider = language_provider(settings);
        assert!(provider.configuration_error().is_some(), "{settings}");
        let rust = provider.language_for_name("rust").unwrap();
        assert_eq!(
            provider.language_for_filename(Path::new("a.rs")),
            Some(rust)
        );
    }
}
