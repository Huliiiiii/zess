use std::{fmt::Write, ops::Range};

use crate::PathFilter;

use crate::project_match_ranges;

use super::TreeFile;

#[derive(Default)]
pub(super) struct FileMatches {
    pub(super) status: Vec<Range<usize>>,
    pub(super) rename: Vec<Range<usize>>,
    pub(super) path: Vec<Range<usize>>,
}

impl FileMatches {
    pub(super) fn find(file: &TreeFile<'_>, filter: &PathFilter) -> Option<Self> {
        let path = file.path();
        if !filter.is_in_scope(path) {
            return None;
        }
        let pattern = filter.pattern();
        if pattern.is_match(path) {
            return Some(Self {
                path: pattern.match_ranges(path),
                ..Self::default()
            });
        }

        let mut candidate = String::new();
        match file {
            TreeFile::Changed(entry) => {
                let (index, worktree) = entry.status.porcelain_codes();
                candidate.push_str(index);
                candidate.push_str(worktree);
            }
            TreeFile::Committed(file) => {
                write!(candidate, "{}", file.status)
                    .expect("Git status should format into a String");
            }
        }
        candidate.push(' ');
        let status_end = candidate.len();
        file.append_rename(&mut candidate);
        let path_start = candidate.len();
        candidate.push_str(path);
        if !pattern.is_match(&candidate) {
            return None;
        }

        let matches = pattern.match_ranges(&candidate);
        Some(Self {
            status: project_match_ranges(&matches, 0..status_end, 0).collect(),
            rename: project_match_ranges(&matches, status_end..path_start, 0).collect(),
            path: project_match_ranges(&matches, path_start..candidate.len(), 0).collect(),
        })
    }
}
