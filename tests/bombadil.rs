#![cfg(unix)]

use std::{
    fmt::Write as _,
    fs::{self, File},
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use zess_ipc::framing;
use zess_protocol::{ClientMessage, MAX_MESSAGE_BYTES, ServerMessage};

const BOMBADIL_VERSION: &str = "0.7.10";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    server: ChildGuard,
    root: tempfile::TempDir,
    workspace: PathBuf,
    socket: PathBuf,
}

fn diff_lines(marker: &str) -> String {
    let mut lines = String::new();
    for line in 0..40 {
        writeln!(lines, "{marker}_{line:02}").unwrap();
    }
    lines
}

fn git_flow_version(first: &str, second: &str, third: &str) -> String {
    let mut lines = String::new();
    for line in 0..60 {
        let marker = match line {
            5 | 6 => first,
            30 | 31 => second,
            50 | 51 => third,
            _ => "BASELINE_ALPHA",
        };
        writeln!(lines, "let value = {marker}_{line:02}").unwrap();
    }
    lines
}

const OLD_IMPL: &str = r"// Quantify the borrow of the fields independently of any lifetime in the input record.
impl<B, K: InputRecord> RegisterParameters<B> for K";
const NEW_IMPL: &str = r"// Quantify over field borrows independently of any lifetimes in `K`.
// Since `K::Values<'a>` requires `K: 'a`, using it under `for<'a>` would
// require `K: 'static` and rule out records that borrow local data.
impl<I, K: InputRecord> RegisterParameters<I> for K";

const OLD_STATEMENT: &str = "        let statement = NamedStatement::new(self.handle, self.lease);";
const NEW_STATEMENT: &str =
    "        let statement = NamedStatement::new(self.handle, self.lease, sql);";

const OLD_COMMIT: &str = r#"        if ready {
            tx_repo
                .commit()
                .await
                .db_context("commit correction submission")?;
        }"#;
const NEW_COMMIT: &str = r#"        tx_repo
            .commit()
            .await
            .db_context("commit correction submission")?;"#;

fn parameters(header: &str, limit: u8, updated_calls: bool) -> String {
    let (statement, commit) = if updated_calls {
        (NEW_STATEMENT, NEW_COMMIT)
    } else {
        (OLD_STATEMENT, OLD_COMMIT)
    };

    format!(
        "{header}
where
    K: Sized,
{{
    fn count(&self) -> usize {{
        self.fields().len()
    }}
}}

const LIMIT: usize = {limit};

fn submit(&self, ready: bool) -> Result<()> {{
    if let Some(sql) = self.sql() {{
{statement}
{commit}
        let _ = statement;
    }}
    Ok(())
}}
"
    )
}

fn git(workspace: &Path, arguments: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(arguments)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()?;
    ensure!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn prepare_git_fixture(workspace: &Path, case: &str) -> Result<()> {
    if case == "input" {
        return Ok(());
    }

    let (file, baseline, worktree) = match case {
        "git-flow" => (
            "diff.txt",
            git_flow_version("BASELINE_ALPHA", "BASELINE_ALPHA", "BASELINE_ALPHA"),
            git_flow_version("WORKTREE_DELTA", "STAGED_FAR", "WORKTREE_LAST"),
        ),
        "alignment" => (
            "parameters.rs",
            parameters(OLD_IMPL, 1, false),
            parameters(NEW_IMPL, 2, true),
        ),
        _ => (
            "diff.txt",
            diff_lines("BASELINE_ALPHA"),
            diff_lines("WORKTREE_BETA"),
        ),
    };

    fs::write(workspace.join(file), baseline)?;
    let driver = if case == "git-flow" { "false" } else { "" };
    for arguments in [
        &["init", "--quiet"][..],
        &["config", "user.name", "Terminal fixture"],
        &["config", "user.email", "terminal@example.invalid"],
        &["config", "commit.gpgsign", "false"],
        &["config", "core.hooksPath", "/dev/null"],
        &["config", "diff.external", driver],
        &["add", "."],
        &["commit", "--quiet", "-m", "Terminal fixture baseline"],
    ] {
        git(workspace, arguments)?;
    }

    if case == "git-flow" {
        let historical = git_flow_version("HISTORICAL_BETA", "BASELINE_ALPHA", "BASELINE_ALPHA");
        // The second line is already staged, so the first project hunk is partially staged.
        let index = git_flow_version("STAGED_GAMMA", "STAGED_FAR", "STAGED_LAST")
            .replace("STAGED_GAMMA_06", "WORKTREE_DELTA_06");
        fs::write(workspace.join(file), historical)?;
        git(workspace, &["add", file])?;
        git(
            workspace,
            &["commit", "--quiet", "-m", "Replace historical lines"],
        )?;
        fs::write(workspace.join(file), index)?;
        git(workspace, &["add", file])?;
    }

    fs::write(workspace.join(file), worktree)?;
    if case == "layers" {
        git(workspace, &["add", file])?;
    }

    Ok(())
}

impl Fixture {
    fn new(case: &str) -> Result<Self> {
        let root = tempfile::Builder::new()
            .prefix("zess-bombadil-")
            .tempdir()?;
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("origin.txt"), "abcdef\n")?;
        prepare_git_fixture(&workspace, case)?;
        let config = root.path().join("init.w");
        let settings = match case {
            // The project-wide "u" remains bound while the Index is being
            // refreshed. Expose selection readiness on a separate hint.
            "git-flow" => {
                r#"configure
  editor
    theme "zed-one-dark"
  keys git-selection-staged (normal select)
    ("space" "g" "?") "diff.apply-selection"
"#
            }
            "alignment" => "configure\n  editor\n    theme \"zed-one-dark\"\n",
            "pages" => {
                r#"configure
  files
    double-click-command "data.move-down"
  keys git-diff-editor (normal select)
    ("C-g" "a") "diff.apply-selection"
"#
            }
            _ => "",
        };
        fs::write(&config, settings)?;
        let socket = root.path().join("session.sock");
        let server = Command::new(env!("CARGO_BIN_EXE_zess"))
            .arg("server")
            .arg("--workspace")
            .arg(&workspace)
            .arg("--socket")
            .arg(&socket)
            .arg("--config")
            .arg(config)
            .arg("origin.txt")
            .current_dir(root.path())
            .env("XDG_CONFIG_HOME", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_PAGER", "cat")
            .stdout(Stdio::null())
            .stderr(File::create(root.path().join("server.log"))?)
            .spawn()
            .map(ChildGuard)?;
        let mut fixture = Self {
            server,
            root,
            workspace,
            socket,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            if let Ok(stream) = UnixStream::connect(&fixture.socket) {
                break stream;
            }
            ensure!(
                fixture.server.0.try_wait()?.is_none(),
                "server exited during startup: {}",
                fs::read_to_string(fixture.root.path().join("server.log"))?
            );
            ensure!(Instant::now() < deadline, "server startup timed out");
            thread::sleep(Duration::from_millis(10));
        };
        stream.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        framing::write(&mut stream, &ClientMessage::Status)?;
        let response = framing::read(&mut BufReader::new(stream), MAX_MESSAGE_BYTES)?
            .context("server exited before reporting its initial status")?;
        ensure!(
            matches!(framing::decode(&response)?, ServerMessage::Status { .. }),
            "expected server status before starting Bombadil"
        );
        Ok(fixture)
    }
}

#[derive(Deserialize)]
struct TraceEntry {
    #[serde(default)]
    action: Option<Value>,
    #[serde(default)]
    snapshots: Vec<Snapshot>,
}

#[derive(Deserialize)]
struct Snapshot {
    name: Option<String>,
    value: Value,
}

#[derive(Deserialize)]
struct Journey {
    step: String,
    completed: bool,
    checkpoints: Vec<String>,
    exited: bool,
    #[serde(rename = "exitCode")]
    exit_code: Option<i32>,
}

fn read_trace(directory: &Path) -> Result<(Journey, Vec<Value>)> {
    let mut journey = None;
    let mut actions = Vec::new();
    for line in BufReader::new(File::open(directory.join("trace.jsonl"))?).lines() {
        let entry: TraceEntry = serde_json::from_str(&line?)?;
        actions.extend(entry.action);
        for snapshot in entry.snapshots {
            if snapshot.name.as_deref() == Some("journey") {
                journey = Some(serde_json::from_value(snapshot.value)?);
            }
        }
    }
    Ok((
        journey.context("trace contains no journey snapshots")?,
        actions,
    ))
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        ensure!(Instant::now() < deadline, "process exceeded {timeout:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn bombadil_executable() -> Result<PathBuf> {
    let bombadil =
        PathBuf::from(std::env::var_os("BOMBADIL_BIN").unwrap_or_else(|| "bombadil".into()));
    let bombadil = if bombadil.is_relative() && bombadil.components().count() > 1 {
        std::env::current_dir()?.join(bombadil)
    } else {
        bombadil
    };
    let version = Command::new(&bombadil)
        .arg("--version")
        .output()
        .context("run Bombadil 0.7.10; put it on PATH or set BOMBADIL_BIN")?;
    ensure!(version.status.success(), "Bombadil --version failed");
    ensure!(
        String::from_utf8(version.stdout)?.trim() == format!("bombadil {BOMBADIL_VERSION}"),
        "these terminal specifications require Bombadil {BOMBADIL_VERSION}"
    );
    Ok(bombadil)
}

fn run_bombadil(
    executable: &Path,
    case: &str,
    fixture: &Fixture,
    output: &Path,
    reproduce: Option<&Path>,
) -> Result<()> {
    let mut command = Command::new(executable);
    command
        .args(["terminal", "test", "--specification"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/bombadil/{case}.ts")))
        .args([
            "--time-limit",
            "40s",
            "--quiescence-timeout-ms",
            "50",
            "--exit-on-violation",
            "--output-path",
        ])
        .arg(output);
    if let Some(directory) = reproduce {
        command.arg("--reproduce").arg(directory);
    }
    let mut child = command
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_zess"))
        .arg("attach")
        .arg("--workspace")
        .arg(&fixture.workspace)
        .arg("--socket")
        .arg(&fixture.socket)
        .current_dir(&fixture.workspace)
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .env("XDG_CONFIG_HOME", fixture.root.path())
        .env("XDG_RUNTIME_DIR", fixture.root.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat")
        .stdout(File::create(output.join("bombadil.stdout"))?)
        .stderr(File::create(output.join("bombadil.stderr"))?)
        .spawn()
        .map(ChildGuard)?;
    let status =
        wait_for_exit(&mut child.0, Duration::from_secs(50)).context("wait for Bombadil")?;
    ensure!(
        status.success(),
        "Bombadil failed: {status}: {}",
        fs::read_to_string(output.join("bombadil.stderr"))?
    );
    Ok(())
}

fn explore(
    case: &str,
    checkpoints: &[&str],
    expected_files: &[(&str, &[u8])],
    expected_index: &[(&str, &[u8])],
) -> Result<()> {
    let bombadil = bombadil_executable()?;
    let output_root = std::env::var_os("BOMBADIL_OUTPUT_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("target/bombadil"),
        PathBuf::from,
    );
    fs::create_dir_all(&output_root)?;
    let output_root = output_root.canonicalize()?;
    let output = tempfile::Builder::new()
        .prefix(&format!("{case}-"))
        .tempdir_in(&output_root)?
        .keep();
    eprintln!("Bombadil {case}: {}", output.display());
    let mut fixture = Fixture::new(case)?;
    let result = (|| {
        let reproduce = std::env::var_os("BOMBADIL_REPRODUCE")
            .map(|directory| PathBuf::from(directory).canonicalize())
            .transpose()
            .context("open the Bombadil trace to reproduce")?;
        run_bombadil(&bombadil, case, &fixture, &output, reproduce.as_deref())?;
        let (journey, actions) = read_trace(&output)?;
        ensure!(journey.completed, "incomplete journey at {}", journey.step);
        ensure!(
            journey.exited && journey.exit_code == Some(0),
            "terminal did not exit normally"
        );
        ensure!(!actions.is_empty(), "trace contains no actions");
        for checkpoint in checkpoints {
            ensure!(
                journey
                    .checkpoints
                    .iter()
                    .any(|observed| observed == checkpoint),
                "missing checkpoint {checkpoint}"
            );
        }
        ensure!(
            wait_for_exit(&mut fixture.server.0, Duration::from_secs(2))?.success(),
            "server did not exit successfully after closing its final view"
        );
        for (name, expected) in expected_files {
            let actual = fs::read(fixture.workspace.join(name))?;
            ensure!(actual == *expected, "saved {name} differs: {actual:?}");
        }
        for (name, expected) in expected_index {
            let actual = git(&fixture.workspace, &["show", &format!(":{name}")])?;
            ensure!(
                actual == *expected,
                "staged {name} differs: {}",
                String::from_utf8_lossy(&actual)
            );
        }
        if case == "layers" {
            let commit = git(
                &fixture.workspace,
                &["log", "-1", "--format=%s", "--name-only"],
            )?;
            ensure!(
                commit == b"Update diff fixture\n\ndiff.txt\n",
                "unexpected commit: {}",
                String::from_utf8_lossy(&commit)
            );
        }
        if let Some(directory) = reproduce {
            let (original, expected_actions) = read_trace(&directory)?;
            ensure!(
                actions == expected_actions,
                "replayed action sequence differs"
            );
            ensure!(
                journey.checkpoints == original.checkpoints,
                "replayed checkpoints differ"
            );
        }
        Ok(())
    })();
    for (name, expected) in expected_files {
        fs::write(output.join(format!("{name}.expected")), expected)?;
        match fs::read(fixture.workspace.join(name)) {
            Ok(actual) => fs::write(output.join(name), actual)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    fs::copy(
        fixture.root.path().join("server.log"),
        output.join("server.log"),
    )?;
    result.with_context(|| format!("artifacts: {}", output.display()))
}

#[test]
#[ignore = "requires Bombadil 0.7.10; set BOMBADIL_BIN or install it on PATH"]
fn browser_pages_preserve_unsaved_text_while_staging_selected_diff_rows() -> Result<()> {
    let baseline = diff_lines("BASELINE_ALPHA");
    let index = baseline.replace(
        "BASELINE_ALPHA_35\nBASELINE_ALPHA_36\n",
        "WORKTREE_BETA_35\nWORKTREE_BETA_36\n",
    );
    explore(
        "pages",
        &[
            "unsaved-origin-selected",
            "files-opened",
            "double-click-moves-from-the-clicked-file",
            "files-help-opened",
            "files-help-resized",
            "git-sidebar-and-project-diff-opened",
            "closing-project-diff-returns-to-files",
            "first-return-preserves-selection",
            "first-return-edited",
            "git-reopened-from-origin",
            "project-diff-focused-for-history",
            "history-opened",
            "commit-files-opened",
            "commit-preview-focused",
            "historical-source-opens-at-the-selected-line",
            "jump-back-restores-historical-preview",
            "jump-forward-restores-historical-source",
            "closing-historical-source-restores-preview-focus",
            "files-from-commit-preview",
            "closing-history-restores-project-diff",
            "second-return-preserves-selection",
            "second-return-edited",
            "file-diff-focused",
            "diff-help-opened",
            "mouse-selected-replacements",
            "configured-command-stages-selected-replacements",
            "closing-worktree-restores-the-edited-file",
            "origin-saved",
            "closed-normally",
        ],
        &[
            ("origin.txt", b"UN#AVED_abcdef\n"),
            ("diff.txt", diff_lines("WORKTREE_BETA").as_bytes()),
        ],
        &[("diff.txt", index.as_bytes())],
    )
}

#[test]
#[ignore = "requires Bombadil 0.7.10; set BOMBADIL_BIN or install it on PATH"]
fn git_aligns_similar_lines_and_stages_only_the_selected_hunk() -> Result<()> {
    explore(
        "alignment",
        &["aligned-impl", "first-hunk-staged", "closed-normally"],
        &[("parameters.rs", parameters(NEW_IMPL, 2, true).as_bytes())],
        &[("parameters.rs", parameters(NEW_IMPL, 1, false).as_bytes())],
    )
}

#[test]
#[ignore = "requires Bombadil 0.7.10; set BOMBADIL_BIN or install it on PATH"]
fn git_reuses_the_scratch_pane_and_returns_to_the_file_comparison_after_commit() -> Result<()> {
    explore(
        "layers",
        &[
            "git-reuses-both-panes",
            "closing-sidebar-restores-origin",
            "closing-diff-restores-scratch",
            "closing-scratch-restores-copy",
            "unedited-message-returns-to-comparison",
            "unsaved-message-resumed",
            "saved-message-returns-to-comparison",
            "saved-message-resumed",
            "commit-restores-file-comparison",
            "closing-comparison-restores-unsaved-origin",
            "closed-normally",
        ],
        &[
            ("origin.txt", b"abcdef\n"),
            ("diff.txt", diff_lines("WORKTREE_BETA").as_bytes()),
        ],
        &[],
    )
}

#[test]
#[ignore = "requires Bombadil 0.7.10; set BOMBADIL_BIN or install it on PATH"]
fn git_project_diff_stages_an_overlap_and_unstages_the_selected_hunk() -> Result<()> {
    let index = git_flow_version("WORKTREE_DELTA", "BASELINE_ALPHA", "STAGED_LAST");
    let worktree = git_flow_version("WORKTREE_DELTA", "STAGED_FAR", "WORKTREE_LAST");
    explore(
        "git-flow",
        &[
            "project-diff-opened",
            "overlap-focused",
            "overlap-staged-and-visible-hunk-kept-in-place",
            "one-line-selected",
            "staged-selection-ready",
            "selected-hunk-unstaged-in-place",
            "last-hunk-focused",
            "git-sidebar-refocused",
            "history-opened",
            "historical-commit-files-opened",
            "historical-preview-defaults-to-split",
            "historical-preview-unified-layout",
            "historical-preview-split-layout-restored",
            "historical-old-side-focused",
            "historical-old-side-opens-parent-version",
            "closed-normally",
        ],
        &[("diff.txt", worktree.as_bytes())],
        &[("diff.txt", index.as_bytes())],
    )
}

#[test]
#[ignore = "requires Bombadil 0.7.10; set BOMBADIL_BIN or install it on PATH"]
fn cancelling_temporary_input_preserves_text_and_named_registers() -> Result<()> {
    explore(
        "input",
        &[
            "goto-prefix-visible",
            "goto-prefix-cancelled",
            "window-prefix-with-count",
            "window-prefix-cancelled",
            "count-does-not-leak",
            "first-candidate-and-documentation",
            "tab-completes-command",
            "completed-command-cancelled",
            "enter-executes-selected-candidate",
            "register-selected-for-command",
            "register-command-cancelled",
            "named-register-preserved",
            "register-output-saved",
            "previous-buffer-restores-origin",
            "closed-normally",
        ],
        &[
            ("origin.txt", b"ZXbcdef\n"),
            ("register-output.txt", b"ZAFTER"),
        ],
        &[],
    )
}
