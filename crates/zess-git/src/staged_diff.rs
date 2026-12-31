use anyhow::{Result, ensure};

use crate::{
    BlobRead, ComparisonContent, DiffSide, DiffTarget, Execution, Repository,
    live_diff::{UnsupportedIndexEntry, parse_index_entry},
};

pub(super) const INDEX_BLOB_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StagedDiff {
    pub original: String,
    pub original_oid: String,
    pub staged: String,
    pub staged_oid: String,
    pub patch: Option<String>,
}

struct StagedSources {
    original: String,
    original_oid: String,
    staged: String,
    staged_oid: String,
}

#[derive(Debug)]
enum UnavailableStagedSource {
    UnsupportedOriginal,
    OriginalTooLarge,
    StagedTooLarge,
}

impl std::fmt::Display for UnavailableStagedSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedOriginal => "Last Commit is not a regular file",
            Self::OriginalTooLarge => "Last Commit exceeds the comparison size limit",
            Self::StagedTooLarge => "Staged exceeds the comparison size limit",
        })
    }
}

impl std::error::Error for UnavailableStagedSource {}

pub struct IndexBlob {
    pub oid: String,
    pub content: ComparisonContent<String>,
}

impl Repository {
    pub(super) fn check_index_blob_size(
        &self,
        oid: &str,
        execution: &impl Execution,
    ) -> Result<()> {
        let size = self.git_checked(&["cat-file", "-s", oid], execution)?;
        let size: usize = std::str::from_utf8(&size)?.trim_end().parse()?;
        ensure!(
            size <= INDEX_BLOB_LIMIT,
            UnavailableStagedSource::StagedTooLarge
        );
        Ok(())
    }

    /// Read the unfiltered Index blob used on the staged side of a comparison.
    pub fn index_blob(&self, path: &str, execution: &impl Execution) -> Result<Option<IndexBlob>> {
        self.path(path)?;
        let entry = self.git_checked(
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                path,
            ],
            execution,
        )?;
        let Some(entry) = parse_index_entry(path, &entry)? else {
            return Ok(None);
        };
        self.check_index_blob_size(&entry.oid, execution)?;
        let bytes = self.git_checked(&["cat-file", "blob", &entry.oid], execution)?;
        Ok(Some(IndexBlob {
            oid: entry.oid,
            content: ComparisonContent::from_bytes(bytes),
        }))
    }

    fn staged_sources(
        &self,
        target: &DiffTarget,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<StagedSources>> {
        let original_path = target.original_path.as_deref().unwrap_or(&target.path);
        self.path(original_path)?;
        let (original, original_oid) = if let Some(oid) = self.head_oid(execution)? {
            match self.blob(&oid, original_path, execution)? {
                BlobRead::File(blob) => {
                    let ComparisonContent::Text(text) =
                        ComparisonContent::from_bytes(blob.bytes.to_vec())
                    else {
                        return Ok(ComparisonContent::Binary);
                    };
                    (text, blob.oid)
                }
                BlobRead::Missing => (String::new(), String::new()),
                BlobRead::UnsupportedObject => {
                    anyhow::bail!(UnavailableStagedSource::UnsupportedOriginal)
                }
                BlobRead::TooLarge => {
                    anyhow::bail!(UnavailableStagedSource::OriginalTooLarge)
                }
            }
        } else {
            (String::new(), String::new())
        };

        let (staged, staged_oid) = if let Some(blob) = self.index_blob(&target.path, execution)? {
            let ComparisonContent::Text(staged) = blob.content else {
                return Ok(ComparisonContent::Binary);
            };
            (staged, blob.oid)
        } else {
            (String::new(), String::new())
        };

        Ok(ComparisonContent::Text(StagedSources {
            original,
            original_oid,
            staged,
            staged_oid,
        }))
    }

    /// Reads the right-side source when a staged comparison can display text.
    pub fn staged_comparison_text(
        &self,
        target: &DiffTarget,
        execution: &impl Execution,
    ) -> Result<Option<String>> {
        match self.staged_sources(target, execution) {
            Ok(ComparisonContent::Text(sources)) => Ok(Some(sources.staged)),
            Ok(ComparisonContent::Binary) => Ok(None),
            Err(error)
                if error.is::<UnavailableStagedSource>() || error.is::<UnsupportedIndexEntry>() =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn staged_diff(
        &self,
        target: &DiffTarget,
        execution: &impl Execution,
    ) -> Result<ComparisonContent<StagedDiff>> {
        let ComparisonContent::Text(StagedSources {
            original,
            original_oid,
            staged,
            staged_oid,
        }) = self.staged_sources(target, execution)?
        else {
            return Ok(ComparisonContent::Binary);
        };
        let raw = self.diff(
            &target.path,
            target.original_path.as_deref(),
            Some(DiffSide::Staged),
            execution,
        )?;
        let mut header = raw.lines().take_while(|line| !line.starts_with("@@ "));
        let patch = if target.original_path.is_none()
            || header.any(|line| line.starts_with("rename from "))
        {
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
        Ok(ComparisonContent::Text(StagedDiff {
            original,
            original_oid,
            staged,
            staged_oid,
            patch,
        }))
    }
}
