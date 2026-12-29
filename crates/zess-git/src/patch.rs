use std::{collections::BTreeSet, fmt::Write as _, ops::RangeInclusive, path::Path};

use anyhow::{Context, Result, bail, ensure};
use gix::{bstr::BStr, quote::ansi_c};
use zess_platform::ProcessSpec;

use crate::{DiffSide, Execution, PatchRequest, Repository};

/// Zero-based row in the exact raw patch shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct PatchRow(pub usize);

#[derive(Clone, Copy, PartialEq)]
pub enum LineKind {
    Context,
    Addition,
    Deletion,
    NoNewline,
}

pub struct PatchLine<'a> {
    pub row: PatchRow,
    pub kind: LineKind,
    pub raw: &'a str,
}

pub struct Hunk<'a> {
    pub row: PatchRow,
    pub old_start: usize,
    pub new_start: usize,
    pub lines: Vec<PatchLine<'a>>,
}

impl Hunk<'_> {
    pub fn rows(&self) -> RangeInclusive<PatchRow> {
        self.row..=self.lines.last().map_or(self.row, |line| line.row)
    }

    fn selected_changes(
        &self,
        reverse: bool,
        selected: impl Fn(PatchRow) -> bool,
    ) -> Option<SelectedHunk> {
        if !self.lines.iter().any(|line| {
            selected(line.row) && matches!(line.kind, LineKind::Addition | LineKind::Deletion)
        }) {
            return None;
        }
        let mut body = String::new();
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut deferred_context = String::new();
        let mut skipped_new = false;
        let mut lines = self.lines.iter().peekable();
        while let Some(line) = lines.next() {
            let newline = if lines
                .peek()
                .is_some_and(|line| line.kind == LineKind::NoNewline)
            {
                lines.next().map_or_else(Default::default, |line| line.raw)
            } else {
                ""
            };
            let old_side = matches!(
                (line.kind, reverse),
                (LineKind::Deletion, false) | (LineKind::Addition, true)
            );
            let selected = selected(line.row);
            let kind = if selected || line.kind == LineKind::Context {
                line.kind
            } else if old_side {
                LineKind::Context
            } else {
                skipped_new = true;
                continue;
            };
            old_count += usize::from(matches!(kind, LineKind::Context | LineKind::Deletion));
            new_count += usize::from(matches!(kind, LineKind::Context | LineKind::Addition));
            if !selected && old_side {
                deferred_context.push(' ');
                deferred_context.push_str(&line.raw[1..]);
                deferred_context.push_str(newline);
                continue;
            }
            // Retained old lines follow selected insertions in a replacement
            // block. A skipped insertion splits that block, fixing the next
            // selected insertion after those retained lines instead.
            if line.kind == LineKind::Context || old_side || skipped_new {
                body.push_str(&deferred_context);
                deferred_context.clear();
            }
            if line.kind == LineKind::Context {
                skipped_new = false;
            }
            body.push_str(line.raw);
            body.push_str(newline);
        }
        body.push_str(&deferred_context);

        Some(SelectedHunk {
            body,
            old_count,
            new_count,
        })
    }
}

struct SelectedHunk {
    body: String,
    old_count: usize,
    new_count: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum FileChange {
    Modified,
    Added,
    Deleted,
}

struct FilePatch<'a> {
    change: FileChange,
    header: Vec<&'a str>,
    hunks: Vec<Hunk<'a>>,
}

impl<'a> FilePatch<'a> {
    fn changes(&self) -> impl Iterator<Item = &PatchLine<'a>> {
        self.hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| matches!(line.kind, LineKind::Addition | LineKind::Deletion))
    }

    fn path_headers(&self) -> Result<[&'a str; 2]> {
        let header = |prefix| {
            self.header
                .iter()
                .find_map(|line| line.strip_prefix(prefix))
                .context("staging requires a complete raw Git patch")
        };
        Ok([header("--- ")?, header("+++ ")?])
    }

    fn checked_paths<'p>(
        &self,
        path: &'p str,
        original: Option<&'p str>,
    ) -> Result<[Option<&'p str>; 2]> {
        let [old, new] = self.path_headers()?;
        let mut paths = [None; 2];
        for ((header, prefix), path_slot) in [(old, "a/"), (new, "b/")].into_iter().zip(&mut paths)
        {
            let header = header.trim_end_matches('\n');
            if header == "/dev/null" {
                continue;
            }
            // Git appends a tab after paths containing spaces.
            let header = header.trim_end_matches('\t');
            let (decoded, consumed) = ansi_c::undo(BStr::new(header))?;
            ensure!(consumed == header.len(), "invalid quoted Git patch path");
            let affected = std::str::from_utf8(decoded.as_ref())?
                .strip_prefix(prefix)
                .context("patch path has no canonical prefix")?;
            let affected = Path::new(affected);
            let requested = [Some(path), original]
                .into_iter()
                .flatten()
                .find(|requested| Path::new(requested) == affected)
                .with_context(|| {
                    format!(
                        "Selected Git patch changes an unselected path: {}",
                        affected.display()
                    )
                })?;
            *path_slot = Some(requested);
        }
        Ok(paths)
    }
}

pub struct RawPatch<'a> {
    files: Vec<FilePatch<'a>>,
}

impl<'a> RawPatch<'a> {
    /// Parse Git's unified patch grammar; hunk lengths delimit content, so file
    /// contents resembling headers cannot become metadata.
    pub fn parse(raw: &'a str) -> Result<Self> {
        let mut files: Vec<FilePatch<'a>> = Vec::new();
        let mut lines = raw.split_inclusive('\n').enumerate().peekable();
        while let Some((row, raw)) = lines.next() {
            let line = raw.trim_end_matches('\n');
            if line.starts_with("diff --git ") {
                files.push(FilePatch {
                    change: FileChange::Modified,
                    header: vec![raw],
                    hunks: Vec::new(),
                });
                continue;
            }
            // Read-only diff consumers can also supply a unified hunk fragment.
            if files.is_empty() && line.starts_with("@@ -") {
                files.push(FilePatch {
                    change: FileChange::Modified,
                    header: Vec::new(),
                    hunks: Vec::new(),
                });
            }
            let file = files.last_mut().context("patch has no Git file header")?;
            let Some(ranges) = line.strip_prefix("@@ -") else {
                ensure!(file.hunks.is_empty(), "unexpected data after patch hunk");
                if line.starts_with("new file mode ") {
                    file.change = FileChange::Added;
                }
                if line.starts_with("deleted file mode ") {
                    file.change = FileChange::Deleted;
                }
                file.header.push(raw);
                continue;
            };
            let (old, ranges) = ranges.split_once(" +").context("invalid old hunk range")?;
            let (new, _) = ranges.split_once(" @@").context("invalid new hunk range")?;
            let (old_start, mut old_left) = parse_range(old)?;
            let (new_start, mut new_left) = parse_range(new)?;
            let mut hunk = Hunk {
                row: PatchRow(row),
                old_start,
                new_start,
                lines: Vec::new(),
            };
            while old_left != 0
                || new_left != 0
                || lines.peek().is_some_and(|(_, line)| line.starts_with('\\'))
            {
                let (row, raw) = lines.next().context("incomplete patch hunk")?;
                let kind = match raw.as_bytes().first() {
                    Some(b' ') => {
                        old_left = old_left.checked_sub(1).context("excess old context")?;
                        new_left = new_left.checked_sub(1).context("excess new context")?;
                        LineKind::Context
                    }
                    Some(b'-') => {
                        old_left = old_left.checked_sub(1).context("excess deletion")?;
                        LineKind::Deletion
                    }
                    Some(b'+') => {
                        new_left = new_left.checked_sub(1).context("excess addition")?;
                        LineKind::Addition
                    }
                    Some(b'\\') if raw.trim_end_matches('\n') == "\\ No newline at end of file" => {
                        LineKind::NoNewline
                    }
                    _ => bail!("invalid patch content line"),
                };
                hunk.lines.push(PatchLine {
                    row: PatchRow(row),
                    kind,
                    raw,
                });
            }
            file.hunks.push(hunk);
        }
        Ok(Self { files })
    }

    pub fn hunks(&self) -> impl Iterator<Item = &Hunk<'a>> {
        self.files.iter().flat_map(|file| &file.hunks)
    }

    fn selected_files<'p>(
        &'p self,
        rows: &'p [RangeInclusive<PatchRow>],
    ) -> impl Iterator<Item = &'p FilePatch<'a>> {
        self.files.iter().filter(move |file| {
            file.changes()
                .any(|line| rows.iter().any(|range| range.contains(&line.row)))
        })
    }

    pub fn selection(&self, side: DiffSide, rows: &[RangeInclusive<PatchRow>]) -> Result<String> {
        let selected = |row| rows.iter().any(|range| range.contains(&row));
        let reverse = side == DiffSide::Staged;
        let input_only_prefix = if reverse { '+' } else { '-' };
        let mut result = String::new();
        for file in self.selected_files(rows) {
            let [old, new] = file.path_headers()?;
            let renamed = file
                .header
                .iter()
                .any(|line| line.starts_with("rename from "));
            let creates_index_file = matches!(
                (file.change, side),
                (FileChange::Added, DiffSide::Unstaged) | (FileChange::Deleted, DiffSide::Staged)
            ) || (renamed && !reverse);
            if creates_index_file
                || (file.change != FileChange::Modified
                    && file.changes().all(|line| selected(line.row)))
            {
                for header in &file.header {
                    result.push_str(header);
                }
            } else {
                // Selecting content keeps an existing index file's mode, even
                // when every content change is selected. Creation/deletion
                // metadata is only needed when the index file itself changes.
                result.push_str("--- ");
                // The Index already contains the destination of a staged
                // rename. Reverse only the selected content at that path.
                if old == "/dev/null\n" || renamed {
                    write_opposite_path(&mut result, new, 'a')?;
                } else {
                    result.push_str(old);
                }
                result.push_str("+++ ");
                if new == "/dev/null\n" {
                    write_opposite_path(&mut result, old, 'b')?;
                } else {
                    result.push_str(new);
                }
            }
            let mut offset = 0isize;
            let mut output_ended = false;
            for hunk in &file.hunks {
                let Some(SelectedHunk {
                    body,
                    old_count,
                    new_count,
                }) = hunk.selected_changes(reverse, selected)
                else {
                    continue;
                };
                let mut output_line = false;
                for line in body.lines() {
                    if line.starts_with('\\') {
                        output_ended |= output_line;
                    } else {
                        output_line = !line.starts_with(input_only_prefix);
                        ensure!(
                            !output_line || !output_ended,
                            "Selected changes would join lines at the end of the file. Select the whole replacement."
                        );
                    }
                }
                let (old_start, new_start) = if reverse {
                    let new_start = hunk.new_start;
                    let old_start = new_start.saturating_add_signed(
                        -offset + isize::from(new_count == 0) - isize::from(old_count == 0),
                    );
                    (old_start, new_start)
                } else {
                    let old_start = hunk.old_start;
                    let new_start = old_start.saturating_add_signed(
                        offset + isize::from(old_count == 0) - isize::from(new_count == 0),
                    );
                    (old_start, new_start)
                };
                write!(
                    result,
                    "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n{body}"
                )?;
                let delta = new_count
                    .checked_signed_diff(old_count)
                    .context("Selected Git hunk line count difference is too large")?;
                offset += delta;
            }
        }
        ensure!(!result.is_empty(), "select an added or deleted line");
        Ok(result)
    }
}

fn parse_range(range: &str) -> Result<(usize, usize)> {
    let (start, count): (usize, usize) = match range.split_once(',') {
        Some((start, count)) => (start.parse()?, count.parse()?),
        None => (range.parse()?, 1),
    };
    start
        .checked_add(count)
        .context("hunk range end overflows")?;
    Ok((start, count))
}

fn write_opposite_path(output: &mut String, path: &str, side: char) -> Result<()> {
    let (quote, path) = path
        .strip_prefix('"')
        .map_or(("", path), |path| ("\"", path));
    ensure!(
        path.starts_with(['a', 'b']) && path.as_bytes().get(1) == Some(&b'/'),
        "patch path has no canonical prefix"
    );
    output.push_str(quote);
    output.push(side);
    output.push_str(&path[1..]);
    Ok(())
}

struct IndexPatch {
    side: DiffSide,
    contents: String,
}

impl IndexPatch {
    fn check_clean_filters(
        repository: &Repository,
        paths: BTreeSet<&str>,
        cancellation: &impl Execution,
    ) -> Result<()> {
        let drivers = repository.git_filter_drivers(cancellation)?;
        if !drivers.values().any(super::GitFilterDriver::cleans_content) {
            return Ok(());
        }
        for path in paths {
            let attrs = repository
                .git_checked(&["check-attr", "-z", "filter", "--", path], cancellation)?;
            let driver = attrs
                .split(|&byte| byte == 0)
                .nth(2)
                .context("invalid Git filter attributes")?;
            if let Ok(driver) = std::str::from_utf8(driver) {
                ensure!(
                    !drivers
                        .get(driver)
                        .is_some_and(super::GitFilterDriver::cleans_content),
                    "Cannot stage Git diff lines for {path} because it uses a clean filter. Stage from the editable Git comparison or stage the whole file."
                );
            }
        }
        Ok(())
    }

    fn prepare(
        repository: &Repository,
        request: &PatchRequest,
        cancellation: &impl Execution,
    ) -> Result<Self> {
        let text = repository.diff(
            &request.path,
            request.original_path.as_deref(),
            Some(request.side),
            cancellation,
        )?;
        ensure!(
            text == request.raw,
            "Git diff changed; refreshed preview, select the changes again"
        );
        let patch = RawPatch::parse(&text)?;
        let contents = patch.selection(request.side, &request.rows)?;
        let mut paths = BTreeSet::new();
        for file in patch.selected_files(&request.rows) {
            paths.extend(
                file.checked_paths(&request.path, request.original_path.as_deref())?
                    .into_iter()
                    .flatten(),
            );
        }
        if request.side == DiffSide::Unstaged {
            Self::check_clean_filters(repository, paths, cancellation)?;
        }
        Ok(Self {
            side: request.side,
            contents,
        })
    }

    fn apply(
        self,
        repository: &Repository,
        index: Option<&Path>,
        cancellation: &impl Execution,
    ) -> Result<()> {
        let prefix = repository.git_checked(&["rev-parse", "--show-prefix"], cancellation)?;
        let prefix = std::str::from_utf8(&prefix)?
            .strip_suffix('\n')
            .context("invalid Git workspace prefix")?;
        let root = repository.git_checked(&["rev-parse", "--show-toplevel"], cancellation)?;
        let root = std::str::from_utf8(&root)?
            .strip_suffix('\n')
            .context("invalid Git repository root")?;
        let mut command = ProcessSpec::new("git");
        command.args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "apply",
            "--cached",
            "--whitespace=nowarn",
        ]);
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        if self.side == DiffSide::Staged {
            command.arg("--reverse");
        }
        if !prefix.is_empty() {
            command.arg(format!("--directory={prefix}"));
        }
        command
            .arg("-")
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0");
        let output = cancellation
            .output_mutation(&command, self.contents.as_bytes())
            .context("cannot apply selected Git patch")?;
        if !output.status.success() {
            bail!(
                "git apply: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

impl Repository {
    pub fn apply_patch(&self, request: &PatchRequest, cancellation: &impl Execution) -> Result<()> {
        IndexPatch::prepare(self, request, cancellation)?.apply(self, None, cancellation)
    }

    pub(super) fn apply_patch_to_index(
        &self,
        request: &PatchRequest,
        index: &Path,
        cancellation: &impl Execution,
    ) -> Result<()> {
        IndexPatch::prepare(self, request, cancellation)?.apply(self, Some(index), cancellation)
    }
}
