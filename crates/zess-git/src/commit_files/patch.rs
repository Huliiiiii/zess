use std::io::{self, Write};

use anyhow::Result;
use gix::{
    ObjectId,
    bstr::{BStr, ByteVec},
    diff::blob::{
        Diff, InternedInput, UnifiedDiff,
        unified_diff::{ConsumeHunk, DiffLineKind, HunkHeader},
    },
    prelude::ObjectIdExt,
    quote::ansi_c,
};

use super::Change;
use crate::CommitFileStatus;

pub(super) fn render(
    change: &Change,
    lines: Option<(&InternedInput<&[u8]>, &Diff)>,
    prefix: &str,
    repository: &gix::Repository,
) -> Result<String> {
    let source = change.original_path.as_deref().unwrap_or(&change.path);
    let destination = &change.path;
    let quote = |path: &str| ansi_c::quote(BStr::new(path)).to_string();
    let old = quote(&format!("a/{prefix}{source}"));
    let new = quote(&format!("b/{prefix}{destination}"));
    let mut patch = Vec::new();
    writeln!(patch, "diff --git {old} {new}")?;

    let (before, after, common_mode) = match (change.old, change.new) {
        (None, Some(entry)) => {
            writeln!(patch, "new file mode {:06o}", entry.mode.value())?;
            (ObjectId::null(entry.id.kind()), entry.id, None)
        }
        (Some(entry), None) => {
            writeln!(patch, "deleted file mode {:06o}", entry.mode.value())?;
            (entry.id, ObjectId::null(entry.id.kind()), None)
        }
        (Some(before), Some(after)) => {
            let common_mode = if before.mode == after.mode {
                Some(before.mode)
            } else {
                writeln!(patch, "old mode {:06o}", before.mode.value())?;
                writeln!(patch, "new mode {:06o}", after.mode.value())?;
                None
            };
            (before.id, after.id, common_mode)
        }
        (None, None) => unreachable!("a tree change has at least one entry"),
    };

    let rewrite = match change.status {
        CommitFileStatus::Renamed { similarity } => Some(("rename", similarity)),
        CommitFileStatus::Copied { similarity } => Some(("copy", similarity)),
        _ => None,
    };
    if let Some((kind, similarity)) = rewrite {
        writeln!(patch, "similarity index {similarity}%")?;
        writeln!(patch, "{kind} from {}", quote(&format!("{prefix}{source}")))?;
        writeln!(
            patch,
            "{kind} to {}",
            quote(&format!("{prefix}{destination}"))
        )?;
    }
    if before == after {
        return Ok(patch.into_string_lossy());
    }

    let abbreviated = |id: ObjectId, other: ObjectId| {
        if id.is_null() {
            "0".repeat(other.attach(repository).shorten_or_id().hex_len())
        } else if change
            .old
            .or(change.new)
            .is_some_and(|entry| entry.mode.is_commit())
        {
            id.to_hex_with_len(7).to_string()
        } else {
            id.attach(repository).shorten_or_id().to_string()
        }
    };
    write!(
        patch,
        "index {}..{}",
        abbreviated(before, after),
        abbreviated(after, before)
    )?;
    if let Some(mode) = common_mode {
        write!(patch, " {:06o}", mode.value())?;
    }
    writeln!(patch)?;

    let old = if change.old.is_some() {
        &old
    } else {
        "/dev/null"
    };
    let new = if change.new.is_some() {
        &new
    } else {
        "/dev/null"
    };
    let Some((input, diff)) = lines else {
        writeln!(patch, "Binary files {old} and {new} differ")?;
        return Ok(patch.into_string_lossy());
    };
    if input.before.is_empty() && input.after.is_empty() {
        return Ok(patch.into_string_lossy());
    }
    for (label, path) in [("---", old), ("+++", new)] {
        let separator = if path.contains(' ') { "\t" } else { "" };
        writeln!(patch, "{label} {path}{separator}")?;
    }
    let patch = UnifiedDiff::new(diff, input, Hunks(patch), Default::default()).consume()?;
    Ok(patch.into_string_lossy())
}

struct Hunks(Vec<u8>);

impl ConsumeHunk for Hunks {
    type Out = Vec<u8>;

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        write!(self.0, "@@")?;
        for (sign, start, len) in [
            ('-', header.before_hunk_start, header.before_hunk_len),
            ('+', header.after_hunk_start, header.after_hunk_len),
        ] {
            write!(self.0, " {sign}")?;
            match len {
                0 => write!(self.0, "{},0", start - 1)?,
                1 => write!(self.0, "{start}")?,
                _ => write!(self.0, "{start},{len}")?,
            }
        }
        writeln!(self.0, " @@")?;
        for &(kind, line) in lines {
            self.0.push(kind.to_prefix() as u8);
            self.0.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                self.0
                    .extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {
        self.0
    }
}
