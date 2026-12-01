use anyhow::{Context, Result, ensure};

use crate::{BlobRead, DiffSide, DiffTarget, Execution, Repository, live_diff::parse_index_entry};

#[derive(Debug)]
pub struct StagedDiff {
    pub original: String,
    pub staged: String,
    pub staged_oid: String,
    pub patch: Option<String>,
}

impl Repository {
    pub fn staged_diff(
        &self,
        target: &DiffTarget,
        execution: &impl Execution,
    ) -> Result<StagedDiff> {
        self.path(&target.path)?;
        let original_path = target.original_path.as_deref().unwrap_or(&target.path);
        self.path(original_path)?;
        let head = self.git(&["rev-parse", "--quiet", "--verify", "HEAD"], execution)?;
        let (original, original_oid) = if head.status.success() {
            let oid = std::str::from_utf8(&head.stdout)?.trim_end();
            match self.blob(oid, original_path, execution)? {
                BlobRead::File(blob) => {
                    let text =
                        std::str::from_utf8(&blob.bytes).context("Last Commit is not UTF-8")?;
                    ensure!(!text.contains('\0'), "Last Commit is binary");
                    (text.to_owned(), blob.oid)
                }
                BlobRead::Missing => (String::new(), String::new()),
                BlobRead::UnsupportedObject => anyhow::bail!("Last Commit is not a regular file"),
                BlobRead::TooLarge => {
                    anyhow::bail!("Last Commit exceeds the comparison size limit")
                }
            }
        } else {
            ensure!(head.status.code() == Some(1), "cannot read Git HEAD");
            (String::new(), String::new())
        };

        let entry = self.git_checked(
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                &target.path,
            ],
            execution,
        )?;
        let (staged, staged_oid) = if let Some(entry) = parse_index_entry(&target.path, &entry)? {
            let size = self.git_checked(&["cat-file", "-s", &entry.oid], execution)?;
            let size: usize = std::str::from_utf8(&size)?.trim_end().parse()?;
            ensure!(
                size <= 2 * 1024 * 1024,
                "Staged exceeds the comparison size limit"
            );
            let staged = self.git_checked(&["cat-file", "blob", &entry.oid], execution)?;
            ensure!(!staged.contains(&0), "Staged is binary");
            (
                String::from_utf8(staged).context("Staged is not UTF-8")?,
                entry.oid,
            )
        } else {
            (String::new(), String::new())
        };

        let patch = if target.original_path.is_none() {
            let raw = self.diff(&target.path, None, Some(DiffSide::Staged), execution)?;
            let objects = raw.lines().find_map(|line| {
                let line = line.strip_prefix("index ")?;
                let ids = line.split_whitespace().next()?;
                ids.split_once("..")
            });
            let same_object = |oid: &str, prefix: &str| {
                if oid.is_empty() {
                    prefix.bytes().all(|byte| byte == b'0')
                } else {
                    oid.starts_with(prefix)
                }
            };
            if let Some((before, after)) = objects {
                ensure!(
                    same_object(&original_oid, before) && same_object(&staged_oid, after),
                    "Git comparison changed; reopen the file"
                );
                Some(raw)
            } else {
                None
            }
        } else {
            None
        };
        Ok(StagedDiff {
            original,
            staged,
            staged_oid,
            patch,
        })
    }
}
