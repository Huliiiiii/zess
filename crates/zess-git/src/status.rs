use std::fmt;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeStruct};

use crate::{DiffSide, FileStatus, StagingStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackedChange {
    Unmodified,
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
}

impl TrackedChange {
    fn from_porcelain(code: u8) -> Result<Self> {
        Ok(match code {
            b' ' => Self::Unmodified,
            b'M' => Self::Modified,
            b'T' => Self::TypeChanged,
            b'A' => Self::Added,
            b'D' => Self::Deleted,
            b'R' => Self::Renamed,
            b'C' => Self::Copied,
            _ => bail!("invalid Git porcelain status code {code:#04x}"),
        })
    }

    const fn porcelain_code(self) -> &'static str {
        match self {
            Self::Unmodified => " ",
            Self::Modified => "M",
            Self::TypeChanged => "T",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeConflict {
    BothDeleted,
    AddedByUs,
    DeletedByThem,
    AddedByThem,
    DeletedByUs,
    BothAdded,
    BothModified,
}

impl MergeConflict {
    const fn porcelain_codes(self) -> (&'static str, &'static str) {
        match self {
            Self::BothDeleted => ("D", "D"),
            Self::AddedByUs => ("A", "U"),
            Self::DeletedByThem => ("U", "D"),
            Self::AddedByThem => ("U", "A"),
            Self::DeletedByUs => ("D", "U"),
            Self::BothAdded => ("A", "A"),
            Self::BothModified => ("U", "U"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeEntryStatus {
    Untracked,
    Ignored,
    Unmerged(MergeConflict),
    Tracked {
        index: TrackedChange,
        worktree: TrackedChange,
    },
}

impl WorktreeEntryStatus {
    pub(crate) fn from_porcelain(index: u8, worktree: u8) -> Result<Self> {
        Ok(match (index, worktree) {
            (b'?', b'?') => Self::Untracked,
            (b'!', b'!') => Self::Ignored,
            (b'D', b'D') => Self::Unmerged(MergeConflict::BothDeleted),
            (b'A', b'U') => Self::Unmerged(MergeConflict::AddedByUs),
            (b'U', b'D') => Self::Unmerged(MergeConflict::DeletedByThem),
            (b'U', b'A') => Self::Unmerged(MergeConflict::AddedByThem),
            (b'D', b'U') => Self::Unmerged(MergeConflict::DeletedByUs),
            (b'A', b'A') => Self::Unmerged(MergeConflict::BothAdded),
            (b'U', b'U') => Self::Unmerged(MergeConflict::BothModified),
            (index, worktree) => Self::Tracked {
                index: TrackedChange::from_porcelain(index)?,
                worktree: TrackedChange::from_porcelain(worktree)?,
            },
        })
    }

    pub const fn porcelain_codes(self) -> (&'static str, &'static str) {
        match self {
            Self::Untracked => ("?", "?"),
            Self::Ignored => ("!", "!"),
            Self::Unmerged(conflict) => conflict.porcelain_codes(),
            Self::Tracked { index, worktree } => {
                (index.porcelain_code(), worktree.porcelain_code())
            }
        }
    }

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde's serialize_with attribute passes a reference to the field"
    )]
    pub(crate) fn serialize_porcelain<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let (index, worktree) = self.porcelain_codes();
        let mut status = serializer.serialize_struct("PorcelainStatus", 3)?;
        status.serialize_field("index", index)?;
        status.serialize_field("worktree", worktree)?;
        status.serialize_field("untracked", &matches!(self, Self::Untracked))?;
        status.end()
    }

    pub(crate) fn deserialize_porcelain<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct PorcelainStatus {
            index: String,
            worktree: String,
        }

        let status = PorcelainStatus::deserialize(deserializer)?;
        let ([index], [worktree]) = (status.index.as_bytes(), status.worktree.as_bytes()) else {
            return Err(serde::de::Error::custom(
                "Git porcelain status codes must be single bytes",
            ));
        };
        Self::from_porcelain(*index, *worktree).map_err(serde::de::Error::custom)
    }

    pub(crate) const fn has_original_path(self) -> bool {
        matches!(
            self,
            Self::Tracked {
                index: TrackedChange::Renamed | TrackedChange::Copied,
                ..
            } | Self::Tracked {
                worktree: TrackedChange::Renamed | TrackedChange::Copied,
                ..
            }
        )
    }

    pub(crate) fn is_rename(self, side: DiffSide) -> bool {
        match self {
            Self::Tracked { index, worktree } => {
                let change = match side {
                    DiffSide::Staged => index,
                    DiffSide::Unstaged => worktree,
                };
                change == TrackedChange::Renamed
            }
            _ => false,
        }
    }

    pub(crate) fn has_changes(self, side: DiffSide) -> bool {
        use TrackedChange::Unmodified;

        match self {
            Self::Untracked => side == DiffSide::Unstaged,
            Self::Ignored => false,
            Self::Unmerged(_) => true,
            Self::Tracked { index, worktree } => match side {
                DiffSide::Staged => index != Unmodified,
                DiffSide::Unstaged => worktree != Unmodified,
            },
        }
    }

    pub(crate) const fn staging_status(self) -> StagingStatus {
        use TrackedChange::Unmodified;

        match self {
            Self::Untracked => StagingStatus::Untracked,
            Self::Ignored => StagingStatus::Ignored,
            Self::Unmerged(_) => StagingStatus::Conflict,
            Self::Tracked { index, worktree } => match (index, worktree) {
                (Unmodified, Unmodified) => StagingStatus::Unmodified,
                (Unmodified, _) => StagingStatus::Unstaged,
                (_, Unmodified) => StagingStatus::Staged,
                _ => StagingStatus::Both,
            },
        }
    }

    pub(crate) const fn file_status(self) -> FileStatus {
        use TrackedChange::{Added, Deleted};

        match self {
            Self::Tracked { index: Deleted, .. }
            | Self::Tracked {
                worktree: Deleted, ..
            }
            | Self::Unmerged(
                MergeConflict::BothDeleted
                | MergeConflict::DeletedByUs
                | MergeConflict::DeletedByThem,
            ) => FileStatus::Deleted,
            Self::Tracked { index: Added, .. }
            | Self::Tracked {
                worktree: Added, ..
            }
            | Self::Unmerged(
                MergeConflict::BothAdded | MergeConflict::AddedByUs | MergeConflict::AddedByThem,
            )
            | Self::Untracked => FileStatus::Added,
            _ => FileStatus::Modified,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CommitFileStatus {
    Added,
    Deleted,
    Modified { dissimilarity: Option<u8> },
    TypeChanged,
    Renamed { similarity: u8 },
    Copied { similarity: u8 },
    Unmerged,
    Unknown,
}

impl CommitFileStatus {
    pub(crate) fn from_name_status(field: &[u8]) -> Result<Self> {
        let (&code, score) = field
            .split_first()
            .context("missing Git name-status code")?;
        let score = || -> Result<u8> {
            ensure!(
                score.len() == 3 && score.iter().all(u8::is_ascii_digit),
                "invalid Git name-status score"
            );
            let score: u8 = std::str::from_utf8(score)?.parse()?;
            ensure!(score <= 100, "invalid Git name-status score");
            Ok(score)
        };
        Ok(match field {
            b"A" => Self::Added,
            b"D" => Self::Deleted,
            b"M" => Self::Modified {
                dissimilarity: None,
            },
            b"T" => Self::TypeChanged,
            b"U" => Self::Unmerged,
            b"X" => Self::Unknown,
            _ => match code {
                b'M' => Self::Modified {
                    dissimilarity: Some(score()?),
                },
                b'R' => Self::Renamed {
                    similarity: score()?,
                },
                b'C' => Self::Copied {
                    similarity: score()?,
                },
                _ => bail!("invalid Git name-status code {code:#04x}"),
            },
        })
    }

    pub(crate) const fn has_original_path(self) -> bool {
        matches!(self, Self::Renamed { .. } | Self::Copied { .. })
    }
}

impl fmt::Display for CommitFileStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added => formatter.write_str("A"),
            Self::Deleted => formatter.write_str("D"),
            Self::Modified {
                dissimilarity: None,
            } => formatter.write_str("M"),
            Self::Modified {
                dissimilarity: Some(score),
            } => write!(formatter, "M{score:03}"),
            Self::TypeChanged => formatter.write_str("T"),
            Self::Renamed { similarity } => write!(formatter, "R{similarity:03}"),
            Self::Copied { similarity } => write!(formatter, "C{similarity:03}"),
            Self::Unmerged => formatter.write_str("U"),
            Self::Unknown => formatter.write_str("X"),
        }
    }
}

impl Serialize for CommitFileStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CommitFileStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = String::deserialize(deserializer)?;
        Self::from_name_status(code.as_bytes()).map_err(serde::de::Error::custom)
    }
}
