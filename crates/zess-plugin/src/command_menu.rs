use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_filter::Filter;
use zess_ui::{DisplayRow, FrameRow, SELECTION_STYLE, Span, clip_spans, fit};

use crate::{
    CommandCatalog, CommandContext, CommandInfo, CommandLineEntry, Keymap, ModeId, ResolvedBinding,
};

static MATCHER: LazyLock<Mutex<Matcher>> =
    LazyLock::new(|| Mutex::new(Matcher::new(Config::DEFAULT)));

pub struct Completion {
    pub prefix: String,
    pub index: usize,
}

#[derive(PartialEq)]
pub struct CommandCandidate {
    pub name: String,
    description: String,
    aliases: Vec<String>,
    matches: Vec<usize>,
    replace_from: usize,
}

impl CommandCandidate {
    fn new(command: &CommandInfo, entry: &CommandLineEntry, matches: Vec<usize>) -> Self {
        Self {
            name: entry.name.clone(),
            description: command.description.clone(),
            aliases: entry.aliases.clone(),
            matches,
            replace_from: 0,
        }
    }

    fn complete(&self, text: &mut String, prefix: String, index: usize) -> Completion {
        text.replace_range(self.replace_from.., &self.name);
        Completion { prefix, index }
    }

    fn documentation(&self) -> Vec<(String, &'static str)> {
        let mut lines = vec![(self.description.clone(), "popup")];
        if let Some((first, rest)) = self.aliases.split_first() {
            let mut aliases = String::from("Aliases: ");
            aliases.push_str(first);
            for alias in rest {
                aliases.push_str(", ");
                aliases.push_str(alias);
            }
            lines.push((aliases, "popup.secondary"));
        }
        lines
    }
}

fn ranked_commands<'a>(
    catalog: &'a CommandCatalog,
    context: CommandContext<'_>,
    prefix: &str,
) -> Vec<(&'a CommandInfo, &'a CommandLineEntry, Vec<usize>)> {
    if let Some(command) = catalog.resolve_command_line(prefix)
        && !command.available_in(context)
    {
        return Vec::new();
    }
    let pattern = Atom::new(
        prefix,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    );
    let mut matcher = MATCHER.lock().unwrap();
    let mut buffer = Vec::new();
    let mut commands = catalog
        .command_line_entries()
        .filter(|(command, _)| command.available_in(context))
        .filter_map(|(command, entry)| {
            std::iter::once(entry.name.as_str())
                .chain(entry.aliases.iter().map(String::as_str))
                .filter_map(|name| {
                    let mut indices = Vec::new();
                    let score = pattern.indices(
                        Utf32Str::new(name, &mut buffer),
                        &mut matcher,
                        &mut indices,
                    )?;
                    let rank = (name != prefix, !name.starts_with(prefix), Reverse(score));
                    Some((rank, name, indices))
                })
                .min_by_key(|(rank, _, _)| *rank)
                .map(|(rank, name, mut indices)| {
                    if name != entry.name {
                        indices.clear();
                        pattern.indices(
                            Utf32Str::new(&entry.name, &mut buffer),
                            &mut matcher,
                            &mut indices,
                        );
                    }
                    (
                        rank,
                        (
                            command,
                            entry,
                            indices.into_iter().map(|index| index as usize).collect(),
                        ),
                    )
                })
        })
        .collect::<Vec<_>>();
    commands.sort_by_key(|(rank, _)| *rank);
    commands
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect()
}

pub fn command_candidates(
    catalog: &CommandCatalog,
    context: CommandContext<'_>,
    prefix: &str,
) -> Vec<CommandCandidate> {
    ranked_commands(catalog, context, prefix)
        .into_iter()
        .map(|(command, entry, matches)| CommandCandidate::new(command, entry, matches))
        .collect()
}

pub fn command_prompt_selection<'a>(
    catalog: &'a CommandCatalog,
    context: CommandContext<'_>,
    text: &str,
    completion: Option<&Completion>,
    width: usize,
    height: usize,
) -> Option<&'a CommandInfo> {
    let prefix = completion.map_or(text, |completion| completion.prefix.as_str());
    if prefix.contains(char::is_whitespace) {
        return None;
    }
    if completion.is_none()
        && (prefix.is_empty()
            || width == 0
            || height == 0
            || catalog.resolve_command_line(prefix).is_some())
    {
        return None;
    }
    let index = completion.map_or(0, |completion| completion.index);
    ranked_commands(catalog, context, prefix)
        .get(index)
        .map(|(command, ..)| *command)
}

fn completion_candidates(
    catalog: &CommandCatalog,
    context: CommandContext<'_>,
    prefix: &str,
) -> Vec<CommandCandidate> {
    if !prefix.contains(char::is_whitespace) {
        return command_candidates(catalog, context, prefix);
    }
    let Some((name, arguments)) = prefix.trim_start().split_once(char::is_whitespace) else {
        return Vec::new();
    };
    let Some(command) = catalog
        .resolve_command_line(name)
        .filter(|command| command.available_in(context))
    else {
        return Vec::new();
    };
    let entry = command.command_line.as_ref().unwrap();
    let arguments = arguments.trim_start();
    let (argument, values) = if !command.subcommand_completions.is_empty()
        && let Some((previous, argument)) = arguments.rsplit_once(char::is_whitespace)
    {
        let previous = previous.split_whitespace().collect::<Vec<_>>().join(" ");
        let Some(values) = command.subcommand_completions.get(&previous) else {
            return Vec::new();
        };
        (argument, values)
    } else {
        (arguments, &command.argument_completions)
    };
    let replace_from = prefix.len() - argument.len();
    let argument = argument.trim_end();
    if values.is_empty() || argument.contains(char::is_whitespace) {
        return Vec::new();
    }

    let pattern = Atom::new(
        argument,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    );
    let mut matcher = MATCHER.lock().unwrap();
    let mut buffer = Vec::new();
    let mut candidates = values
        .iter()
        .filter_map(|name| {
            let mut match_indices = Vec::new();
            let score = pattern.indices(
                Utf32Str::new(name, &mut buffer),
                &mut matcher,
                &mut match_indices,
            )?;
            Some((
                (
                    name != argument,
                    !name.starts_with(argument),
                    Reverse(score),
                ),
                CommandCandidate {
                    name: name.clone(),
                    description: command.description.clone(),
                    aliases: entry.aliases.clone(),
                    matches: match_indices
                        .into_iter()
                        .map(|index| index as usize)
                        .collect(),
                    replace_from,
                },
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(rank, _)| *rank);
    candidates
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect()
}

fn grid_cell_width(entries: &[CommandCandidate], width: usize) -> usize {
    entries
        .iter()
        .map(|candidate| UnicodeWidthStr::width(candidate.name.as_str()) + 2)
        .max()
        .unwrap_or(1)
        .min(width)
        .max(1)
}

#[derive(Clone, Copy)]
pub enum CompletionDirection {
    Next,
    Previous,
    Up,
    Down,
}

pub fn complete_command(
    catalog: &CommandCatalog,
    context: CommandContext<'_>,
    text: &mut String,
    completion: &mut Option<Completion>,
    direction: CompletionDirection,
    width: usize,
) {
    let prefix = completion
        .as_ref()
        .map_or(text.as_str(), |selection| selection.prefix.as_str());
    let candidates = completion_candidates(catalog, context, prefix);
    if candidates.is_empty() {
        return;
    }
    let steps = match direction {
        CompletionDirection::Up | CompletionDirection::Down => {
            (width / grid_cell_width(&candidates, width)).max(1)
        }
        CompletionDirection::Next | CompletionDirection::Previous => 1,
    };
    let current = completion.as_ref().map_or(0, |selection| selection.index);
    let index = match direction {
        CompletionDirection::Next if completion.is_none() => 0,
        CompletionDirection::Previous if completion.is_none() => candidates.len() - 1,
        CompletionDirection::Previous | CompletionDirection::Up => {
            (current + candidates.len() - steps % candidates.len()) % candidates.len()
        }
        CompletionDirection::Next | CompletionDirection::Down => {
            (current + steps) % candidates.len()
        }
    };
    *completion = Some(candidates[index].complete(text, prefix.to_owned(), index));
}

pub fn render_key_hints(
    rows: &mut [FrameRow],
    width: usize,
    title: &str,
    entries: &[(impl AsRef<str>, impl AsRef<str>)],
) -> bool {
    if entries.is_empty() || rows.len() < 3 || width < 8 {
        return false;
    }
    let count = entries.len().min(rows.len() - 2);
    let key_width = entries
        .iter()
        .map(|(key, _)| UnicodeWidthStr::width(key.as_ref()))
        .max()
        .unwrap_or(0)
        .min(20);
    let popup_width = (entries
        .iter()
        .map(|(_, label)| key_width + 2 + UnicodeWidthStr::width(label.as_ref()) + 2)
        .max()
        .unwrap_or(0))
    .max(UnicodeWidthStr::width(title) + 2)
    .min(width)
    .min(64);
    let x = width - popup_width;
    let y = rows.len() - count - 2;
    for offset in 0..=count {
        let (text, style) = if offset == 0 {
            (Cow::Borrowed(title), "status")
        } else {
            let (key, label) = &entries[offset - 1];
            let mut text = fit(key.as_ref(), key_width);
            text.push_str("  ");
            text.push_str(label.as_ref());
            (Cow::Owned(text), "popup")
        };
        let mut text = fit(&text, popup_width - 2);
        text.insert(0, ' ');
        text.push(' ');
        rows[y + offset].spans = clip_spans(std::mem::take(&mut rows[y + offset].spans), x);
        rows[y + offset].spans.push(Span {
            base_style: None,
            text,
            style: style.into(),
        });
    }
    true
}

#[derive(PartialEq)]
pub struct CommandGrid {
    entries: Vec<CommandCandidate>,
    prefix: String,
    selected: Option<usize>,
    documentation: Vec<(String, &'static str)>,
    cell: usize,
    columns: usize,
    count: usize,
    start: usize,
    y: usize,
}

impl CommandGrid {
    pub fn new(
        catalog: &CommandCatalog,
        context: CommandContext<'_>,
        text: &str,
        completion: Option<&Completion>,
        width: usize,
        height: usize,
    ) -> Self {
        let prefix = completion.map_or(text, |completion| completion.prefix.as_str());
        let entries = completion_candidates(catalog, context, prefix);
        let selected =
            (!entries.is_empty()).then(|| completion.map_or(0, |completion| completion.index));
        let documentation = selected
            .and_then(|index| entries.get(index))
            .map(CommandCandidate::documentation)
            .or_else(|| {
                let name = text.split_whitespace().next()?;
                let command = catalog.resolve_command_line(name)?;
                if !command.available_in(context) {
                    return None;
                }
                Some(
                    CommandCandidate::new(command, command.command_line.as_ref()?, Vec::new())
                        .documentation(),
                )
            })
            .unwrap_or_default();
        let documentation = if width == 0 {
            Vec::new()
        } else {
            documentation
                .into_iter()
                .flat_map(|(text, style)| {
                    let mut lines = Vec::new();
                    for line in text.lines() {
                        let mut text = String::new();
                        let mut used = 0;
                        for grapheme in line.graphemes(true) {
                            let size = UnicodeWidthStr::width(grapheme);
                            if used + size > width && !text.is_empty() {
                                lines.push((std::mem::take(&mut text), style));
                                used = 0;
                            }
                            text.push_str(grapheme);
                            used += size;
                        }
                        lines.push((text, style));
                    }
                    lines
                })
                .take(height.saturating_sub(usize::from(!entries.is_empty())))
                .collect()
        };
        let cell = grid_cell_width(&entries, width);
        let columns = (width / cell).max(1);
        let count = if width == 0 {
            0
        } else {
            entries
                .len()
                .div_ceil(columns)
                .min(height - documentation.len())
                .min(8)
        };
        let start =
            (selected.unwrap_or(0) / columns).saturating_sub(count.saturating_sub(1)) * columns;
        let y = height - count - documentation.len();
        CommandGrid {
            entries,
            prefix: prefix.to_owned(),
            selected,
            documentation,
            cell,
            columns,
            count,
            start,
            y,
        }
    }

    pub fn complete(&self, text: &mut String, index: usize) -> Completion {
        self.entries[index].complete(text, self.prefix.clone(), index)
    }

    pub fn hit(&self, x: usize, y: usize, width: usize) -> Option<Option<usize>> {
        if x >= width || y < self.y || y >= self.y + self.documentation.len() + self.count {
            return None;
        }
        if y < self.y + self.documentation.len() {
            return Some(None);
        }
        let column = x / self.cell;
        let index = self.start + (y - self.y - self.documentation.len()) * self.columns + column;
        Some((column < self.columns && index < self.entries.len()).then_some(index))
    }

    pub fn render(&self, rows: &mut [FrameRow], width: usize) {
        for (row, (text, style)) in rows[self.y..].iter_mut().zip(&self.documentation) {
            row.spans = vec![Span {
                base_style: None,
                text: fit(text, width),
                style: (*style).into(),
            }];
        }
        for offset in 0..self.count {
            let mut spans = Vec::<Span>::new();
            for column in 0..self.columns {
                let index = self.start + offset * self.columns + column;
                if let Some(candidate) = self.entries.get(index) {
                    let base = if self.selected == Some(index) {
                        SELECTION_STYLE
                    } else {
                        "popup"
                    };
                    let mut used = 0;
                    for (index, grapheme) in candidate.name.graphemes(true).enumerate() {
                        if grapheme.chars().any(char::is_control) {
                            continue;
                        }
                        let size = UnicodeWidthStr::width(grapheme);
                        if used + size > self.cell {
                            break;
                        }
                        used += size;
                        let style = if candidate.matches.contains(&index) {
                            format!("{base}.match")
                        } else {
                            base.into()
                        };
                        if let Some(last) = spans.last_mut().filter(|span| span.style == style) {
                            last.text.push_str(grapheme);
                        } else {
                            spans.push(Span {
                                base_style: None,
                                text: grapheme.into(),
                                style,
                            });
                        }
                    }
                    if used < self.cell {
                        spans.push(Span {
                            base_style: None,
                            text: " ".repeat(self.cell - used),
                            style: "popup".into(),
                        });
                    }
                }
            }
            rows[self.y + self.documentation.len() + offset].spans = clip_spans(spans, width);
        }
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct HelpOptions {
    key_groups: BTreeMap<String, String>,
}

impl HelpOptions {
    pub fn parse(options: &serde_json::Value) -> anyhow::Result<Self> {
        use anyhow::Context;
        use serde::Deserialize;

        Self::deserialize(options).context("invalid help options")
    }

    pub fn hint_entries(
        &self,
        catalog: &crate::BindingCatalog,
        bindings: Vec<ResolvedBinding<'_>>,
        context: CommandContext<'_>,
        prefix: &[String],
    ) -> Vec<(String, String)> {
        let labels = if catalog.which_key.expand_groups {
            None
        } else {
            Some(&self.key_groups)
        };
        binding_rows(&catalog.commands, bindings, context, prefix, labels)
    }
}

pub fn binding_entries(
    commands: &CommandCatalog,
    bindings: Vec<ResolvedBinding<'_>>,
    context: CommandContext<'_>,
    prefix: &[String],
) -> Vec<(String, String)> {
    binding_rows(commands, bindings, context, prefix, None)
}

fn binding_rows(
    commands: &CommandCatalog,
    bindings: Vec<ResolvedBinding<'_>>,
    context: CommandContext<'_>,
    prefix: &[String],
    key_groups: Option<&BTreeMap<String, String>>,
) -> Vec<(String, String)> {
    let mut entries = Vec::<(String, String)>::new();
    let mut groups = BTreeMap::<_, usize>::new();
    let mut prefixes = BTreeSet::new();
    for binding in bindings {
        if !binding.keys.starts_with(prefix) {
            continue;
        }
        let command = commands.resolve(binding.command);
        if command.is_some_and(|command| !command.available_in(context)) {
            continue;
        }
        let key = &binding.keys[prefix.len()..];
        if let Some(labels) = key_groups
            && let [next, _, ..] = key
        {
            if prefixes.insert(next) {
                let sequence = binding.keys[..=prefix.len()].join(" ");
                let label = labels.get(&sequence).map_or("More keys", String::as_str);
                entries.push((next.clone(), label.to_owned()));
            }
            continue;
        }
        let identity = command.map_or(binding.command, |command| command.id.as_str());
        let group = (binding.scope, identity, binding.argument);
        if let Some(index) = groups.get(&group).copied() {
            let (keys, _) = &mut entries[index];
            keys.push_str(", ");
            if let Some((first, rest)) = key.split_first() {
                keys.push_str(first);
                for key in rest {
                    keys.push(' ');
                    keys.push_str(key);
                }
            }
        } else {
            groups.insert(group, entries.len());
            let description =
                command.map_or(binding.command, |command| command.description.as_str());
            let stack_label = if context.buffer_kind == Some("stack-manager")
                && command.is_some_and(|command| command.native)
            {
                crate::StackCommand::parse(identity, binding.argument)
                    .ok()
                    .flatten()
                    .and_then(crate::StackCommand::description)
            } else {
                None
            };
            let label = stack_label.unwrap_or_else(|| match binding.argument {
                Some(argument) => format!("{description} ({argument})"),
                None => description.to_owned(),
            });
            entries.push((key.join(" "), label));
        }
    }
    entries
}

pub fn help_rows(
    commands: &CommandCatalog,
    keymap: &Keymap,
    context: CommandContext<'_>,
    mode: ModeId,
) -> Vec<DisplayRow> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for binding in keymap.effective_bindings_ids(context.scopes, mode) {
        if commands
            .resolve(binding.command)
            .is_some_and(|command| !command.available_in(context))
        {
            continue;
        }
        groups.entry(binding.scope).or_default().push(binding);
    }
    let mut rows = Vec::new();
    for scope in context.scopes.iter().copied().rev() {
        let Some(bindings) = groups.remove(&scope) else {
            continue;
        };
        rows.push(DisplayRow {
            text: keymap.scope_label_id(scope).map_or_else(
                || keymap.identities().scope_name(scope).to_string(),
                str::to_owned,
            ),
            style: "status".into(),
            ..DisplayRow::default()
        });
        rows.extend(
            binding_entries(commands, bindings, context, &[])
                .into_iter()
                .map(|(key, label)| {
                    let padding = 20usize.saturating_sub(key.width());
                    DisplayRow {
                        text: format!("{key}{:padding$} {label}", ""),
                        id: key,
                        ..DisplayRow::default()
                    }
                }),
        );
    }
    rows
}

pub fn filter_help_rows(rows: &[DisplayRow], filter: &Filter) -> Vec<DisplayRow> {
    if filter.is_empty() {
        return rows.to_vec();
    }

    let mut matches = Vec::new();
    let mut heading = None;
    for row in rows {
        if row.id.is_empty() {
            heading = Some(row);
        } else if filter.is_match(&row.text) {
            matches.extend(heading.take().cloned());
            matches.push(row.clone());
        }
    }
    matches
}
