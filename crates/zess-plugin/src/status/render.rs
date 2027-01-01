use std::{
    borrow::Cow,
    fmt::{self, Write as _},
};

use serde_json::Value;
use zess_ui::Span;

use super::{
    StatusConfig, StatusContent, StatusContext, StatusElement, StatusLine, format_mode_label,
    status_format_template,
};

fn span(text: impl Into<String>, style: &str) -> Span {
    Span {
        text: text.into(),
        style: style.into(),
        base_style: None,
    }
}

fn plain(text: impl Into<String>) -> Vec<Span> {
    vec![span(text, "")]
}

struct Formatter<'a> {
    config: &'a StatusConfig,
    context: &'a StatusContext,
}

impl Formatter<'_> {
    fn template(&self, key: &str, fields: &[(&str, fmt::Arguments<'_>)]) -> String {
        let template = status_format_template(Some(self.config), Some(&self.context.options), key)
            .unwrap_or_default();
        let mut text = String::with_capacity(template.len());
        let mut copied = 0;
        for (start, _) in template.match_indices('{') {
            let Some(&(field, value)) = fields.iter().find(|&&(field, _)| {
                template[start + 1..]
                    .strip_prefix(field)
                    .is_some_and(|tail| tail.starts_with('}'))
            }) else {
                continue;
            };
            text.push_str(&template[copied..start]);
            text.write_fmt(value).unwrap();
            copied = start + field.len() + 2;
        }
        text.push_str(&template[copied..]);
        text
    }

    fn mode(&self) -> Span {
        let mode = self.context.mode.as_deref().unwrap_or("normal");
        let label = self.config.mode_labels.get(mode).map_or_else(
            || Cow::Owned(mode.chars().take(3).collect::<String>().to_uppercase()),
            |label| Cow::Borrowed(label.as_str()),
        );
        let text = format_mode_label(&label, self.context.width, self.context.mode.is_some());
        let style = if self.context.active {
            format!("status.{mode}")
        } else {
            "status.inactive".into()
        };
        Span {
            text,
            style,
            base_style: None,
        }
    }

    fn position(&self) -> String {
        if let StatusContent::Text { position, .. } = &self.context.content {
            format!("{}:{}", position.row, position.column)
        } else {
            String::new()
        }
    }

    fn items(&self) -> String {
        let (selected, items) = match self.context.content {
            StatusContent::Items {
                selection_count,
                item_count,
                ..
            } => (selection_count, item_count),
            _ => (0, 0),
        };
        self.template(
            "items",
            &[
                ("selected", format_args!("{selected}")),
                ("items", format_args!("{items}")),
            ],
        )
    }

    fn history_items(&self) -> String {
        let git = &self.context.plugin_status_data["git"];
        [("ahead", "↑"), ("behind", "↓")]
            .into_iter()
            .filter_map(|(field, arrow)| {
                let count = git[field].as_u64()?;
                (count > 0).then(|| format!("{arrow}{count}"))
            })
            .chain(std::iter::once(self.items()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn pending(&self) -> String {
        let count = self.context.plugin_status_data["files"]["pending_count"]
            .as_u64()
            .unwrap_or(0);
        if count > 0 {
            self.template("pending", &[("count", format_args!("{count}"))])
        } else {
            String::new()
        }
    }

    fn plugin(&self) -> Option<Vec<Span>> {
        let value = &self.context.plugin_status;
        let value = if value.is_object() {
            value.get("text").unwrap_or(&Value::Null)
        } else {
            value
        };
        let parse = |value: &Value| match value {
            Value::String(text) => Some(span(text, "")),
            Value::Object(obj) => Some(span(
                obj.get("text")?.as_str()?,
                obj.get("style").and_then(Value::as_str).unwrap_or(""),
            )),
            _ => None,
        };
        match value {
            Value::Array(values) => values.iter().map(parse).collect(),
            Value::Null => Some(plain("")),
            Value::String(_) | Value::Object(_) => Some(vec![parse(value)?]),
            _ => None,
        }
    }

    fn git_pending(&self) -> bool {
        self.context.plugin_status["git"]["write_command"].is_string()
            || (self.context.plugin_status["error"].is_null()
                || self.context.plugin_status["error"] == false)
                && matches!(
                    self.context.plugin_status["git"]["state"].as_str(),
                    Some("loading" | "refreshing")
                )
    }

    fn git_writing(&self, git: &Value) -> Option<String> {
        if !self.context.loading {
            return None;
        }
        let command = git["write_command"].as_str()?;
        Some(self.template("git-writing", &[("command", format_args!("{command}"))]))
    }

    fn git(&self) -> Vec<Span> {
        let status = &self.context.plugin_status;
        let git = &status["git"];
        let writing = self.git_writing(git);
        if status
            .get("error")
            .is_some_and(|err| !err.is_null() && err != false)
            || !git.is_object()
        {
            return plain(writing.unwrap_or_default());
        }
        match git["state"].as_str() {
            Some("loading") => {
                return plain(if self.context.loading {
                    writing.unwrap_or_else(|| self.template("git-loading", &[]))
                } else {
                    String::new()
                });
            }
            Some("failed") => {
                return plain(writing.unwrap_or_else(|| self.template("git-failed", &[])));
            }
            _ => {}
        }
        let (Some(added), Some(deleted)) = (git["additions"].as_u64(), git["deletions"].as_u64())
        else {
            return plain(writing.unwrap_or_else(|| self.template("git-unavailable", &[])));
        };
        let uncounted = git["unknown_files"].as_u64().unwrap_or(0);
        vec![
            span(
                writing.unwrap_or_else(|| {
                    if self.context.loading && git["state"] == "refreshing" {
                        self.template("git-refreshing", &[])
                    } else {
                        String::new()
                    }
                }),
                "",
            ),
            span(
                self.template("git-added", &[("count", format_args!("{added}"))]),
                "git.added",
            ),
            span("  ", ""),
            span(
                self.template("git-deleted", &[("count", format_args!("{deleted}"))]),
                "git.deleted",
            ),
            span(
                if uncounted > 0 {
                    self.template("git-uncounted", &[("count", format_args!("{uncounted}"))])
                } else {
                    String::new()
                },
                "",
            ),
        ]
    }

    fn component(&self, name: &str) -> Option<Vec<Span>> {
        let ctx = self.context;
        Some(match name {
            "mode" => vec![self.mode()],
            "title" => plain(&ctx.title),
            "modified" => plain(if ctx.modified {
                self.template("modified", &[])
            } else {
                String::new()
            }),
            "deleted" => plain(
                if matches!(ctx.content, StatusContent::Text { deleted: true, .. }) {
                    self.template("deleted", &[])
                } else {
                    String::new()
                },
            ),
            "loading" => plain(if ctx.loading {
                self.template("loading", &[])
            } else {
                String::new()
            }),
            "pending" => plain(self.pending()),
            "items" => plain(if matches!(ctx.content, StatusContent::Items { .. }) {
                self.items()
            } else {
                String::new()
            }),
            "git" => self.git(),
            "position" => plain(self.position()),
            "encoding" => plain(match &ctx.content {
                StatusContent::Text { encoding, .. } => encoding.as_str(),
                _ => "",
            }),
            "source-position" => plain(match ctx.content {
                StatusContent::Diff {
                    new_line, old_line, ..
                } => new_line
                    .or(old_line)
                    .map_or_else(Default::default, |n| n.to_string()),
                _ => String::new(),
            }),
            "text" => plain(match &ctx.content {
                StatusContent::Text {
                    position,
                    selection_count,
                    encoding,
                    ..
                } => self.template(
                    "text",
                    &[
                        ("selections", format_args!("{selection_count}")),
                        (
                            "position",
                            format_args!("{}:{}", position.row, position.column),
                        ),
                        ("encoding", format_args!("{encoding}")),
                    ],
                ),
                _ => String::new(),
            }),
            "plugin" => self.plugin()?,
            _ => return None,
        })
    }

    fn elements(&self, elements: &[StatusElement], separator: &str) -> Option<Vec<Span>> {
        let mut result = Vec::new();
        for element in elements {
            let spans = match element {
                StatusElement::Literal(text) => plain(text),
                StatusElement::Component(name) if self.config.builtin_components.contains(name) => {
                    self.component(name)?
                }
                StatusElement::Component(_) => return None,
                StatusElement::Join {
                    elements,
                    separator,
                } => self.elements(elements, separator)?,
            };
            if spans.iter().any(|span| !span.text.is_empty()) {
                if !result.is_empty() && !separator.is_empty() {
                    result.push(span(separator, ""));
                }
                result.extend(spans);
            }
        }
        Some(result)
    }

    fn builtin(&self, name: &str) -> Option<StatusLine> {
        let ctx = self.context;
        let mut left = vec![self.mode()];
        let (center, right) = match name {
            "default" => {
                let show_git_totals = ctx.kind != "git-history";
                let files = ctx.plugin_status_data["files"].is_object();
                let pending = self.pending();
                left.push(span(" ", ""));
                left.push(span(&ctx.title, ""));
                if ctx.kind != "files" || pending.is_empty() {
                    left.extend(self.component("modified")?);
                }
                left.extend(self.component("deleted")?);
                if !show_git_totals || !self.git_pending() {
                    left.extend(self.component("loading")?);
                }
                if ctx.kind == "git-sidebar" {
                    left.push(span(" ", ""));
                }
                let center = if files { plain("") } else { self.plugin()? };
                let right = if show_git_totals
                    && (ctx.plugin_status["git"].is_object()
                        || ctx
                            .plugin_status
                            .get("error")
                            .is_some_and(|err| !err.is_null() && err != false))
                {
                    self.git()
                } else if !show_git_totals {
                    plain(self.history_items())
                } else if matches!(ctx.content, StatusContent::Text { .. }) {
                    self.component("text")?
                } else {
                    plain(
                        [pending, self.items()]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · "),
                    )
                };
                (center, right)
            }
            "preview" | "diff" => {
                if name == "preview" && ctx.mode.is_none() {
                    left = plain("");
                } else {
                    left.extend(self.component("loading")?);
                }
                (
                    self.plugin()?,
                    self.component(if name == "diff" {
                        "source-position"
                    } else {
                        "text"
                    })?,
                )
            }
            _ => return None,
        };
        Some(StatusLine {
            left,
            center,
            right,
        })
    }
}

impl StatusConfig {
    /// Evaluates registered built-in components and declarative layouts. An opaque script requires its host runtime.
    pub fn format_local(&self, name: &str, context: &StatusContext) -> Option<StatusLine> {
        if !self.builtin_statuslines.contains(name) {
            return None;
        }
        let formatter = Formatter {
            config: self,
            context,
        };
        let layout = self.layouts.get(&context.kind);
        let mut line = formatter.builtin(name)?;
        if let Some(layout) = layout {
            for (region, elements) in [
                (&mut line.left, &layout.left),
                (&mut line.center, &layout.center),
                (&mut line.right, &layout.right),
            ] {
                if let Some(elements) = elements {
                    *region = formatter.elements(elements, "")?;
                }
            }
        }
        Some(line)
    }
}
