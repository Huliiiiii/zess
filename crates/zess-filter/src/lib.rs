use std::{error::Error, fmt, ops::Range};

use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub enum Case {
    Sensitive,
    Insensitive,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum QueryKind {
    #[default]
    Plain,
    Glob,
    Regex,
}

#[derive(Clone, Default, PartialEq)]
pub struct Query {
    pub kind: QueryKind,
    pub text: String,
}

#[derive(Debug)]
pub enum CompileError {
    Glob(globset::Error),
    Regex(regex::Error),
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Glob(error) => write!(formatter, "Invalid glob: {error}"),
            Self::Regex(error) => {
                let message = error.to_string();
                let reason = message.lines().last().unwrap_or(&message);
                write!(
                    formatter,
                    "Invalid regex: {}",
                    reason.trim_start_matches("error: ")
                )
            }
        }
    }
}

impl Error for CompileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Glob(error) => Some(error),
            Self::Regex(error) => Some(error),
        }
    }
}

#[derive(Clone)]
pub struct Filter {
    query: Query,
    matcher: Matcher,
}

#[derive(Clone)]
enum Matcher {
    All,
    Substring { text: String, case: Case },
    Glob { matcher: GlobMatcher, case: Case },
    Regex(Regex),
}

impl Filter {
    pub fn compile_smart_regex(pattern: &str) -> Result<Self, CompileError> {
        let case = if pattern.chars().any(char::is_uppercase) {
            Case::Sensitive
        } else {
            Case::Insensitive
        };
        Self::compile(
            &Query {
                kind: QueryKind::Regex,
                text: pattern.into(),
            },
            case,
        )
    }

    pub fn compile(query: &Query, case: Case) -> Result<Self, CompileError> {
        let pattern = query.text.as_str();
        if pattern.is_empty() {
            return Ok(Self {
                query: query.clone(),
                matcher: Matcher::All,
            });
        }

        let matcher = match query.kind {
            QueryKind::Glob => {
                let pattern = match case {
                    Case::Sensitive => pattern.to_owned(),
                    Case::Insensitive => pattern.to_lowercase(),
                };
                Matcher::Glob {
                    matcher: GlobBuilder::new(&pattern)
                        .literal_separator(true)
                        .build()
                        .map_err(CompileError::Glob)?
                        .compile_matcher(),
                    case,
                }
            }
            QueryKind::Regex => Matcher::Regex(
                RegexBuilder::new(pattern)
                    .case_insensitive(matches!(case, Case::Insensitive))
                    .build()
                    .map_err(CompileError::Regex)?,
            ),
            QueryKind::Plain => Matcher::Substring {
                text: match case {
                    Case::Sensitive => pattern.to_owned(),
                    Case::Insensitive => pattern.to_lowercase(),
                },
                case,
            },
        };
        Ok(Self {
            query: query.clone(),
            matcher,
        })
    }

    pub const fn query(&self) -> &Query {
        &self.query
    }

    pub fn source(&self) -> &str {
        &self.query.text
    }

    pub const fn is_empty(&self) -> bool {
        self.query.text.is_empty()
    }

    pub fn is_match(&self, candidate: &str) -> bool {
        match &self.matcher {
            Matcher::All => true,
            Matcher::Substring {
                text,
                case: Case::Sensitive,
            } => candidate.contains(text),
            Matcher::Substring {
                text,
                case: Case::Insensitive,
            } => candidate.to_lowercase().contains(text),
            Matcher::Glob {
                matcher,
                case: Case::Sensitive,
            } => matcher.is_match(candidate),
            Matcher::Glob {
                matcher,
                case: Case::Insensitive,
            } => matcher.is_match(candidate.to_lowercase()),
            Matcher::Regex(regex) => regex.is_match(candidate),
        }
    }

    /// Returns the nonempty match ranges as byte offsets into the original candidate.
    /// A nonempty glob, when it matches, covers the entire candidate.
    pub fn match_ranges(&self, candidate: &str) -> Vec<Range<usize>> {
        if candidate.is_empty() {
            return Vec::new();
        }

        match &self.matcher {
            Matcher::All => Vec::new(),
            Matcher::Substring {
                text,
                case: Case::Sensitive,
            } => candidate
                .match_indices(text)
                .map(|(start, matched)| start..start + matched.len())
                .collect(),
            Matcher::Substring {
                text,
                case: Case::Insensitive,
            } => {
                let lowercase = candidate.to_lowercase();
                let mut offsets = vec![(0, 0)];
                let mut lowercase_end = 0;
                for (start, ch) in candidate.char_indices() {
                    // Context-sensitive lowercase sigma keeps the same byte length.
                    lowercase_end += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
                    offsets.push((lowercase_end, start + ch.len_utf8()));
                }

                lowercase
                    .match_indices(text)
                    .map(|(start, matched)| {
                        let end = start + matched.len();
                        let first = offsets.partition_point(|&(offset, _)| offset <= start) - 1;
                        let last = offsets.partition_point(|&(offset, _)| offset < end);
                        offsets[first].1..offsets[last].1
                    })
                    .collect()
            }
            Matcher::Glob { .. } => self
                .is_match(candidate)
                .then_some(0..candidate.len())
                .into_iter()
                .collect(),
            Matcher::Regex(regex) => regex
                .find_iter(candidate)
                .map(|matched| matched.range())
                .filter(|range| !range.is_empty())
                .collect(),
        }
    }
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            query: Query::default(),
            matcher: Matcher::All,
        }
    }
}
