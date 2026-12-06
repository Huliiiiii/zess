use std::ops::Range;

use anyhow::{Context, Result, bail};
use zess_filter::{Case, Filter, Query};

#[cfg(test)]
mod tests;

/// Matches canonical workspace-relative paths with `/` separators.
#[derive(Clone, Default)]
pub struct PathFilter {
    scope: Option<PathScope>,
    pattern: Filter,
}

#[derive(Clone)]
struct PathScope {
    path: String,
    query: Query,
}

impl PathFilter {
    /// Compiles a path filter with an optional leading `./path` or quoted path scope.
    /// A single whitespace character separates the scope and the matcher.
    pub fn compile(query: &Query, case: Case) -> Result<Self> {
        let source = query.text.as_str();
        let (path, pattern) = if let Some(path) = source.strip_prefix("./") {
            path.split_once(char::is_whitespace).unwrap_or((path, ""))
        } else if let Some(quote) = source.chars().next().filter(|&ch| ch == '"' || ch == '\'')
            && let Some(path) = source[quote.len_utf8()..].strip_prefix("./")
        {
            let (path, rest) = path
                .split_once(quote)
                .context("Unclosed quoted path scope")?;
            let pattern = match rest.chars().next() {
                None => "",
                Some(separator) if separator.is_whitespace() => &rest[separator.len_utf8()..],
                Some(_) => bail!("Invalid workspace path scope"),
            };
            (path, pattern)
        } else {
            return Ok(Self::unscoped(Filter::compile(query, case)?));
        };

        let mut components = Vec::new();
        for component in path.split('/') {
            match component {
                "" | "." => {}
                ".." => bail!("Invalid workspace path scope"),
                _ => components.push(component),
            }
        }
        let scope = PathScope {
            path: components.join("/"),
            query: query.clone(),
        };
        let pattern = Filter::compile(
            &Query {
                kind: query.kind,
                text: pattern.into(),
            },
            case,
        )?;
        Ok(Self {
            scope: Some(scope),
            pattern,
        })
    }

    /// Filters paths with an already compiled matcher and no directory scope.
    pub const fn unscoped(pattern: Filter) -> Self {
        Self {
            scope: None,
            pattern,
        }
    }

    /// Returns the original query, including the workspace path operand if supplied.
    pub fn query(&self) -> &Query {
        self.scope
            .as_ref()
            .map_or_else(|| self.pattern.query(), |scope| &scope.query)
    }

    pub fn source(&self) -> &str {
        &self.query().text
    }

    pub fn is_empty(&self) -> bool {
        self.source().is_empty()
    }

    /// Returns the selected workspace-relative path, or an empty path for the workspace root.
    pub fn scope(&self) -> Option<&str> {
        self.scope.as_ref().map(|scope| scope.path.as_str())
    }

    pub fn is_in_scope(&self, path: &str) -> bool {
        self.scope().is_none_or(|scope| path_contains(path, scope))
    }

    /// Returns whether this directory is the selected scope or one of its ancestors.
    pub fn contains_scope(&self, directory: &str) -> bool {
        self.scope()
            .is_some_and(|scope| path_contains(scope, directory))
    }

    pub fn is_match(&self, path: &str) -> bool {
        self.is_in_scope(path) && self.pattern.is_match(path)
    }

    pub fn match_ranges(&self, path: &str) -> Vec<Range<usize>> {
        if self.is_in_scope(path) {
            self.pattern.match_ranges(path)
        } else {
            Vec::new()
        }
    }

    /// Exposes the pattern to projections matching additional fields of an in-scope item.
    pub(crate) const fn pattern(&self) -> &Filter {
        &self.pattern
    }
}

fn path_contains(path: &str, directory: &str) -> bool {
    directory.is_empty()
        || path == directory
        || path
            .strip_prefix(directory)
            .is_some_and(|suffix| suffix.starts_with('/'))
}
