use std::{
    borrow::Cow,
    fmt::{Display, Write as _},
};

use anyhow::{Context, Result};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_filter::{Query, QueryKind};
use zess_plugin::command_menu::{
    CommandGrid, Completion, CompletionDirection, binding_entries, command_prompt_selection,
    complete_command, render_key_hints,
};
use zess_plugin::{
    CONFIRMATION_KEY_SCOPE, CommandInvocation, ConfirmationKeys, GitLayoutOptions,
    IdentityRegistry, KeyScopeId, ModeId, Placement,
};
use zess_protocol::bindings::{
    BindingCatalog, BindingCommand, CommandContext, CommandInfo, CommandSurface, HostRequest,
    KeyResolution, KeyState, Keymap,
};
use zess_protocol::workspace_view::DocumentPane;
use zess_ui::{CursorShape, Frame, MouseEvent, MouseKind};

use crate::terminal_frame::{clip_to_width, sanitize};

mod action_preview;
mod code_actions;
pub(crate) mod filter;
mod help;
mod picker;
#[cfg(test)]
mod tests;

use filter::{FilterExit, FilterTarget};
use help::{Help, HelpAction};
use picker::Picker;
pub(super) use picker::PickerItem;

#[derive(Clone, Copy)]
pub(super) enum PromptEvent {
    Changed,
    Submit,
    Cancel,
}

pub(super) enum ClientInput {
    Consumed,
    CancelledKeySequence,
    Unbound,
    Prompt(PromptEvent),
    Command(CommandInvocation),
}

#[derive(Default)]
enum PromptKind {
    #[default]
    Command,
    Picker(Picker),
    HelpFilter {
        kind: QueryKind,
    },
    External {
        label: String,
        scopes: Vec<KeyScopeId>,
        query: Option<QueryKind>,
    },
}

#[derive(Default)]
struct Prompt {
    kind: PromptKind,
    error: Option<String>,
    text: String,
    cursor: usize,
    completion: Option<Completion>,
    command_surface: CommandSurface,
    command_scopes: Vec<KeyScopeId>,
    command_buffer_kind: Option<String>,
}

pub(crate) fn render_prompt(
    frame: &mut Frame,
    label: impl Display,
    text: &str,
    cursor: usize,
    error: Option<&str>,
) {
    if let Some(error) = error
        && let Some(row) = frame.rows.last_mut()
    {
        let width = usize::from(frame.width);
        let text = if width > 0 && UnicodeWidthStr::width(error) > width {
            let mut cells = 1;
            let mut start = error.len();
            for (index, glyph) in error.grapheme_indices(true).rev() {
                cells += UnicodeWidthStr::width(glyph);
                if cells > width {
                    break;
                }
                start = index;
            }
            zess_ui::fit(&format!("…{}", &error[start..]), width)
        } else {
            zess_ui::fit(error, width)
        };
        row.spans = vec![zess_ui::Span {
            text,
            style: "error".into(),
            base_style: None,
        }];
    }
    frame.prompt.clear();
    write!(frame.prompt, "{label}").unwrap();
    frame.prompt.push_str(&text[..cursor]);
    let mut column = 0;
    let mut start = frame.prompt.len();
    // Keep each escaped control character together when scrolling the prompt.
    for (index, grapheme) in frame.prompt.grapheme_indices(true).rev() {
        let (_, columns) = clip_to_width(&sanitize(grapheme), usize::MAX);
        let next_column = column + columns;
        if next_column >= usize::from(frame.width) {
            break;
        }
        column = next_column;
        start = index;
    }
    frame.prompt.drain(..start);
    frame.prompt.push_str(&text[cursor..]);
    frame.cursor_shape = CursorShape::Bar;
    let column = u16::try_from(column).expect("the visible prompt cursor fits the frame width");
    frame.cursor = Some((column, frame.height.saturating_sub(1)));
}

impl Prompt {
    const fn is_external(&self) -> bool {
        matches!(
            self.kind,
            PromptKind::External { .. } | PromptKind::Picker(_)
        )
    }

    fn previous_char(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_char(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.input_changed();
    }

    fn input_changed(&mut self) {
        self.completion = None;
        self.error = match &mut self.kind {
            PromptKind::Picker(picker) => picker
                .filter(&self.text)
                .err()
                .map(|error| error.to_string()),
            _ => None,
        };
    }

    fn edit(&mut self, command: &str, catalog: &BindingCatalog, width: u16) -> bool {
        if !matches!(self.kind, PromptKind::Picker(_)) {
            self.error = None;
        }
        let command = if matches!(
            self.kind,
            PromptKind::Picker(_)
                | PromptKind::HelpFilter { .. }
                | PromptKind::External { query: Some(_), .. }
        ) {
            match command {
                "prompt.complete-left" => "prompt.move-left",
                "prompt.complete-right" => "prompt.move-right",
                other => other,
            }
        } else {
            command
        };
        match command {
            "prompt.move-home" => self.cursor = 0,
            "prompt.move-end" => self.cursor = self.text.len(),
            "prompt.move-left" => self.cursor = self.previous_char(),
            "prompt.move-right" => self.cursor = self.next_char(),
            "prompt.delete-backward" => {
                let start = self.previous_char();
                self.text.drain(start..self.cursor);
                self.cursor = start;
                self.input_changed();
            }
            "prompt.delete-forward" => {
                self.text.drain(self.cursor..self.next_char());
                self.input_changed();
            }
            "prompt.clear" => {
                self.text.clear();
                self.cursor = 0;
                self.input_changed();
            }
            "prompt.toggle-regex" | "prompt.toggle-glob" => {
                if let PromptKind::Picker(Picker { kind: query, .. })
                | PromptKind::HelpFilter { kind: query, .. }
                | PromptKind::External {
                    query: Some(query), ..
                } = &mut self.kind
                {
                    let next = if command == "prompt.toggle-regex" {
                        QueryKind::Regex
                    } else {
                        QueryKind::Glob
                    };
                    *query = if *query == next {
                        QueryKind::Plain
                    } else {
                        next
                    };
                    self.input_changed();
                }
            }
            _ => {
                let direction = match command {
                    "prompt.complete-left" | "prompt.complete-previous" => {
                        CompletionDirection::Previous
                    }
                    "prompt.complete-right" | "prompt.complete-next" => CompletionDirection::Next,
                    "prompt.complete-up" => CompletionDirection::Up,
                    "prompt.complete-down" => CompletionDirection::Down,
                    _ => return false,
                };
                if let PromptKind::Picker(picker) = &mut self.kind {
                    picker.navigate(direction);
                    return true;
                }
                if !matches!(self.kind, PromptKind::Command) {
                    return true;
                }
                complete_command(
                    &catalog.commands,
                    CommandContext {
                        surface: self.command_surface,
                        scopes: &self.command_scopes,
                        buffer_kind: self.command_buffer_kind.as_deref(),
                    },
                    &mut self.text,
                    &mut self.completion,
                    direction,
                    width.into(),
                );
                self.cursor = self.text.len();
            }
        }
        true
    }

    fn apply_filter_event(
        text: &str,
        kind: QueryKind,
        error: &mut Option<String>,
        target: &mut dyn FilterTarget,
        event: PromptEvent,
    ) -> bool {
        match event {
            PromptEvent::Cancel => {
                target.finish_filter(FilterExit::Cancel);
                *error = None;
                true
            }
            PromptEvent::Changed | PromptEvent::Submit => {
                let query = Query {
                    kind,
                    text: text.to_owned(),
                };
                *error = target
                    .set_filter(&query)
                    .err()
                    .map(|error| error.to_string());
                if matches!(event, PromptEvent::Submit) && error.is_none() {
                    target.finish_filter(FilterExit::Accept);
                    return true;
                }
                false
            }
        }
    }

    fn resolve_command_line<'a>(
        &self,
        catalog: &'a BindingCatalog,
        name: &str,
    ) -> Result<&'a CommandInfo> {
        let command = catalog
            .commands
            .resolve_command_line(name)
            .with_context(|| format!("unknown command: {name}"))?;
        command.require_available(
            CommandContext {
                surface: self.command_surface,
                scopes: &self.command_scopes,
                buffer_kind: self.command_buffer_kind.as_deref(),
            },
            name,
        )?;
        Ok(command)
    }

    fn submit(self, catalog: &BindingCatalog, width: u16, height: u16) -> Result<ClientInput> {
        let text = self.text.trim();
        if text.is_empty() {
            return Ok(ClientInput::Consumed);
        }
        let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let selected = command_prompt_selection(
            &catalog.commands,
            CommandContext {
                surface: self.command_surface,
                scopes: &self.command_scopes,
                buffer_kind: self.command_buffer_kind.as_deref(),
            },
            &self.text,
            self.completion.as_ref(),
            width.into(),
            height.saturating_sub(1).into(),
        );
        let command = match selected {
            Some(command) => command,
            None => self.resolve_command_line(catalog, name)?,
        };
        Ok(ClientInput::Command(
            CommandInvocation {
                name: command.id.as_str(),
                argument: Some(argument.trim()),
            }
            .into_owned(),
        ))
    }

    fn render(&self, bindings: &Bindings, frame: &mut Frame) {
        frame
            .rows
            .resize_with(frame.height.saturating_sub(1).into(), Default::default);
        let (label, query) = match &self.kind {
            PromptKind::Command => {
                self.grid(&bindings.catalog, frame.width, frame.height)
                    .render(&mut frame.rows, frame.width.into());
                (":", None)
            }
            PromptKind::Picker(picker) => {
                if let code_actions::Preview::Ready(_, preview) = &picker.preview {
                    let hints = picker::fit_hints(&picker.hints(bindings), frame.width.into());
                    preview.render(frame, self.error.as_deref().unwrap_or(&hints));
                    return;
                }
                picker.render(frame, bindings);
                ("filter", Some(&picker.kind))
            }
            PromptKind::HelpFilter { kind: query, .. } => ("filter", Some(query)),
            PromptKind::External { label, query, .. } => (label.as_str(), query.as_ref()),
        };
        let suffix = match query {
            None => "",
            Some(QueryKind::Plain) => ":",
            Some(QueryKind::Regex) => "(re):",
            Some(QueryKind::Glob) => "(glob):",
        };
        render_prompt(
            frame,
            format_args!("{label}{suffix}"),
            &self.text,
            self.cursor,
            self.error.as_deref(),
        );
    }

    fn grid(&self, catalog: &BindingCatalog, width: u16, height: u16) -> CommandGrid {
        CommandGrid::new(
            &catalog.commands,
            CommandContext {
                surface: self.command_surface,
                scopes: &self.command_scopes,
                buffer_kind: self.command_buffer_kind.as_deref(),
            },
            &self.text,
            self.completion.as_ref(),
            width.into(),
            height.saturating_sub(1).into(),
        )
    }
}

struct Bindings {
    confirmation: Option<ConfirmationKeys>,
    manager_placement: Placement,
    git_options: GitLayoutOptions,
    catalog: BindingCatalog,
    keymap: Keymap,
}

impl Bindings {
    fn command_key(
        &self,
        keys: &[zess_plugin::ResolvedBinding<'_>],
        context: CommandContext<'_>,
        command: &str,
    ) -> Option<String> {
        keys.iter()
            .filter(|binding| {
                self.catalog
                    .commands
                    .resolve(binding.command)
                    .is_some_and(|info| info.id == command && info.available_in(context))
            })
            .min_by_key(|binding| binding.keys.len())
            .map(|binding| binding.keys.join(" "))
    }
}

struct OpenHelp {
    page: Help,
    suspended: Option<Prompt>,
}

impl OpenHelp {
    fn dispatch(
        open: &mut Option<Self>,
        prompt: &mut Option<Prompt>,
        command: &str,
        height: u16,
    ) -> bool {
        if prompt.is_some() {
            return false;
        }
        let Some(help) = open else {
            return false;
        };
        if help.page.focused() && command == "data.filter" {
            let query = help.page.start_filter(height);
            *prompt = Some(Prompt {
                cursor: query.text.len(),
                text: query.text,
                kind: PromptKind::HelpFilter { kind: query.kind },
                ..Prompt::default()
            });
            return true;
        }
        match help.page.command(command, height) {
            HelpAction::Consumed => true,
            HelpAction::Close => {
                *prompt = open
                    .take()
                    .expect("the Help page that handled the command is open")
                    .suspended;
                true
            }
            HelpAction::Unhandled => false,
        }
    }
}

fn key_context<'a>(
    identities: &IdentityRegistry,
    prompt: Option<&'a Prompt>,
    help: Option<&'a OpenHelp>,
    scopes: &'a [KeyScopeId],
    mode: ModeId,
) -> (Cow<'a, [KeyScopeId]>, ModeId) {
    match prompt.map(|prompt| &prompt.kind) {
        Some(PromptKind::Picker(picker)) => (Cow::Owned(picker.scopes(identities)), ModeId::PROMPT),
        Some(PromptKind::Command | PromptKind::HelpFilter { .. }) => (
            Cow::Owned(vec![identities.intern_scope("global")]),
            ModeId::PROMPT,
        ),
        Some(PromptKind::External { scopes, .. }) => (Cow::Borrowed(scopes), ModeId::PROMPT),
        None => {
            help.filter(|help| help.page.focused())
                .map_or((Cow::Borrowed(scopes), mode), |help| {
                    (
                        Cow::Owned(vec![
                            identities.intern_scope("global"),
                            KeyScopeId::FILTER_LIST,
                            identities.intern_scope("data"),
                            identities.intern_scope("help"),
                        ]),
                        help.page.mode(),
                    )
                })
        }
    }
}

pub(super) struct KeyContext<'a> {
    pub scopes: &'a [KeyScopeId],
    pub mode: ModeId,
    pub command_buffer_kind: Option<&'a str>,
    pub focused_scope: Option<KeyScopeId>,
    pub prefix_target: Option<PrefixTarget>,
    pub hint_group: Option<(&'static str, &'a [KeyScopeId])>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PrefixTarget {
    Document(DocumentPane),
    Page(KeyScopeId),
}

#[derive(Default)]
struct KeyPrefix {
    keys: Vec<String>,
    target: Option<PrefixTarget>,
    from_group: bool,
}

impl KeyPrefix {
    fn clear(&mut self) {
        self.keys.clear();
        self.target = None;
        self.from_group = false;
    }

    const fn contextual(&self) -> bool {
        self.target.is_some() || self.from_group
    }

    fn push(&mut self, key: &str, context: &KeyContext<'_>, keymap: &Keymap) {
        if self.keys.is_empty() {
            self.target = context.prefix_target;
        }
        self.keys.push(key.to_owned());
        self.from_group = self.target.is_none()
            && context.hint_group.is_some_and(|(_, group)| {
                keymap
                    .effective_bindings_ids(context.scopes, context.mode)
                    .iter()
                    .any(|binding| {
                        binding.keys.starts_with(&self.keys) && group.contains(&binding.scope)
                    })
            });
    }

    // A capability update can change the effective bindings of the same target.
    // Match the original sequence and check its result against the current bindings.
    fn matching_scopes<'a>(
        &self,
        matching: &'a KeyState,
        target: Option<PrefixTarget>,
        scopes: &'a [KeyScopeId],
        mode: ModeId,
    ) -> Option<&'a [KeyScopeId]> {
        if self.target.is_none() {
            return Some(scopes);
        }
        if self.target != target {
            return None;
        }
        matching.scopes_for_mode(mode)
    }
}

#[derive(Default)]
pub(super) struct ClientEditor {
    identities: IdentityRegistry,
    surface: CommandSurface,
    bindings: Option<Bindings>,
    prompt: Option<Prompt>,
    next_preview_id: u64,
    pending_theme: Option<(u64, String)>,
    help: Option<OpenHelp>,
    prefix: KeyPrefix,
    matching: KeyState,
}

impl ClientEditor {
    pub(super) fn session_manager() -> Self {
        Self {
            surface: CommandSurface::SessionManager,
            ..Self::default()
        }
    }

    pub(super) fn set_catalog(
        &mut self,
        mut catalog: BindingCatalog,
        identities: IdentityRegistry,
    ) {
        let keymap = catalog.bind_keymap(&identities);
        let confirmation = keymap.has_mappings(CONFIRMATION_KEY_SCOPE).then(|| {
            ConfirmationKeys::resolve(&keymap, &catalog.commands)
                .expect("the session validates confirmation keys before publishing bindings")
        });
        self.identities = identities;
        if let Some(help) = &mut self.help {
            help.page.refresh(&catalog, &keymap);
        }
        let options = &catalog.status.view_options;
        let manager_placement = options
            .get("stack-manager")
            .map(Placement::parse)
            .transpose()
            .expect("the session validates Stack Manager placement before publishing bindings")
            .unwrap_or_default();
        let git_options = options
            .get("git")
            .map(GitLayoutOptions::parse)
            .transpose()
            .expect("the session validates Git layout options before publishing bindings")
            .unwrap_or_default();
        self.bindings = Some(Bindings {
            confirmation,
            manager_placement,
            git_options,
            catalog,
            keymap,
        });
        self.prefix.clear();
        self.matching = KeyState::default();
        if let Some(prompt) = &mut self.prompt {
            prompt.completion = None;
        }
    }

    pub(super) fn confirmation_keys(&self) -> &ConfirmationKeys {
        self.bindings
            .as_ref()
            .and_then(|bindings| bindings.confirmation.as_ref())
            .expect("interactive confirmations require the session's confirmation bindings")
    }

    pub(super) fn manager_placement(&self) -> Placement {
        self.bindings
            .as_ref()
            .map_or_default(|bindings| bindings.manager_placement)
    }

    pub(super) fn git_options(&self) -> GitLayoutOptions {
        self.bindings
            .as_ref()
            .map_or_default(|bindings| bindings.git_options)
    }

    pub(super) fn catalog(&self) -> Option<&BindingCatalog> {
        Some(&self.bindings.as_ref()?.catalog)
    }

    pub(super) fn command_key(&self, context: &KeyContext<'_>, command: &str) -> Option<String> {
        if self.prompt_active() || self.help_focused() || !self.prefix.keys.is_empty() {
            return None;
        }
        let bindings = self.bindings.as_ref()?;
        let keys = bindings
            .keymap
            .effective_bindings_ids(context.scopes, context.mode);
        let context_for_command = CommandContext {
            surface: self.surface,
            scopes: context.scopes,
            buffer_kind: context.command_buffer_kind,
        };
        bindings.command_key(&keys, context_for_command, command)
    }

    pub(super) const fn prompt_active(&self) -> bool {
        self.prompt.is_some()
    }

    pub(super) fn command_prompt_active(&self) -> bool {
        self.prompt
            .as_ref()
            .is_some_and(|prompt| matches!(prompt.kind, PromptKind::Command))
    }

    pub(super) fn theme_preview(&self) -> Option<&zess_ui::ThemeStyleLayer> {
        let catalog = self.catalog()?;
        let name = if let Some(prompt) = &self.prompt {
            if !matches!(prompt.kind, PromptKind::Command) {
                return None;
            }
            let (command, argument) = prompt.text.trim().split_once(char::is_whitespace)?;
            let command = prompt.resolve_command_line(catalog, command).ok()?;
            let is_theme = command.id == "theme"
                && matches!(
                    catalog.implementation(&command.id),
                    Some(BindingCommand::Native)
                );
            if !is_theme {
                return None;
            }
            argument.trim()
        } else {
            &self.pending_theme.as_ref()?.1
        };
        catalog.themes.get(name)
    }

    pub(super) fn hold_theme_preview(&mut self, interaction: u64, name: &str) {
        if self
            .catalog()
            .is_some_and(|catalog| catalog.themes.contains_key(name))
        {
            self.pending_theme = Some((interaction, name.into()));
        }
    }

    pub(super) fn finish_theme_preview(&mut self, interaction: u64) -> bool {
        self.pending_theme
            .take_if(|(pending, _)| *pending == interaction)
            .is_some()
    }

    pub(super) fn clear_pending_theme_preview(&mut self) {
        self.pending_theme = None;
    }

    pub(super) fn help_focused(&self) -> bool {
        self.help.as_ref().is_some_and(|help| help.page.focused())
    }

    pub(super) fn source_height(&self, height: u16) -> u16 {
        self.help
            .as_ref()
            .map_or(height, |help| help.page.source_height(height))
    }

    pub(super) fn open_prompt(
        &mut self,
        label: String,
        text: String,
        scopes: &[String],
        query: Option<QueryKind>,
    ) {
        let scopes = scopes
            .iter()
            .map(|name| self.identities.intern_scope(name))
            .collect();
        self.set_external_prompt(Some(Prompt {
            cursor: text.len(),
            text,
            kind: PromptKind::External {
                label,
                scopes,
                query,
            },
            ..Prompt::default()
        }));
    }

    pub(super) fn open_picker(&mut self, title: String, items: Vec<PickerItem>) {
        self.set_external_prompt(Some(Prompt {
            kind: PromptKind::Picker(Picker::new(title, items)),
            ..Prompt::default()
        }));
    }

    pub(super) fn picker_active(&self) -> bool {
        matches!(
            self.prompt.as_ref().map(|prompt| &prompt.kind),
            Some(PromptKind::Picker(_))
        )
    }

    pub(super) fn picker_selection(&self) -> Option<usize> {
        match &self.prompt.as_ref()?.kind {
            PromptKind::Picker(picker) => picker.selection(),
            _ => None,
        }
    }

    pub(super) fn picker_mouse(
        &mut self,
        event: &MouseEvent,
        width: u16,
        height: u16,
        scroll_lines: usize,
    ) -> Option<PromptEvent> {
        let PromptKind::Picker(picker) = &mut self.prompt.as_mut()?.kind else {
            return None;
        };
        picker.mouse(event, width, height, scroll_lines)
    }

    pub(super) fn open_filter_prompt(&mut self, query: Query) {
        self.open_prompt(
            "filter".into(),
            query.text,
            &["global".into()],
            Some(query.kind),
        );
    }

    pub(super) fn filter_prompt_event(
        &mut self,
        target: &mut dyn FilterTarget,
        event: PromptEvent,
    ) -> bool {
        let Some(prompt) = &mut self.prompt else {
            return false;
        };
        let PromptKind::External {
            query: Some(kind), ..
        } = prompt.kind
        else {
            return false;
        };
        let closed =
            Prompt::apply_filter_event(&prompt.text, kind, &mut prompt.error, target, event);
        if closed {
            self.reset_input();
        }
        closed
    }

    pub(super) fn external_prompt(&self) -> bool {
        self.prompt.as_ref().is_some_and(Prompt::is_external)
    }

    pub(super) fn prompt_text(&self) -> &str {
        self.prompt
            .as_ref()
            .map_or("", |prompt| prompt.text.as_str())
    }

    pub(super) fn query_kind(&self) -> Option<QueryKind> {
        match &self.prompt.as_ref()?.kind {
            PromptKind::External { query, .. } => *query,
            PromptKind::HelpFilter { kind, .. } => Some(*kind),
            PromptKind::Picker(picker) => Some(picker.kind),
            PromptKind::Command => None,
        }
    }

    pub(super) fn prompt_error(&self) -> Option<&str> {
        self.prompt.as_ref()?.error.as_deref()
    }

    pub(super) fn set_prompt_error(&mut self, message: String) {
        if let Some(prompt) = &mut self.prompt {
            prompt.error = Some(message);
        }
    }

    pub(super) fn reset_input(&mut self) {
        self.prompt = None;
        self.clear_pending_theme_preview();
        self.prefix.clear();
        self.matching.reset();
    }

    pub(super) fn close_external_prompt(&mut self) {
        self.set_external_prompt(None);
    }

    fn set_external_prompt(&mut self, prompt: Option<Prompt>) {
        if prompt.is_some() || self.external_prompt() {
            self.reset_input();
            self.prompt = prompt;
        }
        // Help can suspend the old input, but the caller owns only one prompt target.
        if let Some(help) = &mut self.help {
            help.suspended.take_if(|prompt| prompt.is_external());
        }
    }

    fn prompt_event(&mut self, event: PromptEvent) -> ClientInput {
        let Some(prompt) = &mut self.prompt else {
            return ClientInput::Consumed;
        };
        match prompt.kind {
            PromptKind::Command => ClientInput::Consumed,
            PromptKind::Picker(ref picker)
                if matches!(event, PromptEvent::Submit) && picker.selection().is_none() =>
            {
                ClientInput::Consumed
            }
            PromptKind::External { .. } | PromptKind::Picker(_) => ClientInput::Prompt(event),
            PromptKind::HelpFilter { kind } => {
                let help = &mut self
                    .help
                    .as_mut()
                    .expect("a Help filter prompt requires its Help page")
                    .page;
                if Prompt::apply_filter_event(&prompt.text, kind, &mut prompt.error, help, event) {
                    self.reset_input();
                }
                ClientInput::Consumed
            }
        }
    }

    pub(super) fn paste(&mut self, text: &str) -> bool {
        if self.preview_active() {
            return true;
        }
        let Some(prompt) = &mut self.prompt else {
            return self.help_focused();
        };
        self.matching.reset();
        self.prefix.clear();
        prompt.insert(&text.replace("\r\n", "\n").replace(['\r', '\n'], " "));
        if !self.external_prompt() {
            self.prompt_event(PromptEvent::Changed);
        }
        true
    }

    pub(super) fn handle_key(
        &mut self,
        key: &str,
        mut context: KeyContext<'_>,
        width: u16,
        height: u16,
    ) -> Result<ClientInput> {
        if self.prompt.is_none()
            && let Some(help) = &mut self.help
            && help.page.focused()
            && help.page.pending_key(key, height)
        {
            return Ok(ClientInput::Consumed);
        }
        let Some(bindings) = &self.bindings else {
            return Ok(ClientInput::Unbound);
        };
        let (key_scopes, key_mode) = key_context(
            &self.identities,
            self.prompt.as_ref(),
            self.help.as_ref(),
            context.scopes,
            context.mode,
        );
        let key = if key == " " { "space" } else { key };
        if self.prompt_active() || self.help_focused() {
            context.prefix_target = None;
            context.hint_group = None;
        }
        let previous = self.matching.clone();
        let Some(matching_scopes) =
            self.prefix
                .matching_scopes(&previous, context.prefix_target, &key_scopes, key_mode)
        else {
            self.matching.reset();
            self.prefix.clear();
            return Ok(ClientInput::CancelledKeySequence);
        };
        if bindings
            .keymap
            .synchronize_ids(&mut self.matching, matching_scopes, key_mode)
        {
            let cancelled = self.prefix.contextual();
            self.prefix.clear();
            if cancelled {
                return Ok(ClientInput::CancelledKeySequence);
            }
        }
        let binding = match bindings.keymap.advance_binding_ids(
            &mut self.matching,
            matching_scopes,
            key_mode,
            key,
        ) {
            KeyResolution::Prefix => {
                self.prefix.push(key, &context, &bindings.keymap);
                return Ok(ClientInput::Consumed);
            }
            KeyResolution::Unbound => {
                if !self.prefix.keys.is_empty() {
                    self.prefix.clear();
                    return Ok(ClientInput::CancelledKeySequence);
                }
                return Ok(self.unbound_key(key));
            }
            KeyResolution::Command(binding) => binding,
        };
        self.prefix.clear();
        if matching_scopes != key_scopes.as_ref()
            && !bindings
                .keymap
                .effective_bindings_ids(&key_scopes, key_mode)
                .contains(&binding)
        {
            return Ok(ClientInput::CancelledKeySequence);
        }
        let command = binding.command;
        let action = bindings
            .catalog
            .commands
            .resolve(command)
            .with_context(|| format!("unknown command: {command}"))?;
        action.require_available(
            CommandContext {
                surface: self.surface,
                scopes: &key_scopes,
                buffer_kind: if self.help_focused() {
                    None
                } else {
                    context.command_buffer_kind
                },
            },
            command,
        )?;
        let invocation = CommandInvocation {
            name: action.id.as_str(),
            argument: binding.argument,
        };
        self.dispatch(invocation.into_owned(), context, width, height)
    }

    fn unbound_key(&mut self, key: &str) -> ClientInput {
        if self.preview_active() {
            return ClientInput::Consumed;
        }
        if let Some(prompt) = &mut self.prompt {
            let text = if key == "space" { " " } else { key };
            if text.chars().count() == 1 && !text.contains(['\n', '\r']) {
                prompt.insert(text);
                if !matches!(prompt.kind, PromptKind::Command) {
                    return self.prompt_event(PromptEvent::Changed);
                }
            } else {
                prompt.completion = None;
            }
            return ClientInput::Consumed;
        }
        if self.help_focused() {
            ClientInput::Consumed
        } else {
            ClientInput::Unbound
        }
    }

    fn open_help(&mut self, context: &KeyContext<'_>) {
        if self.help.is_some() {
            return;
        }
        let Bindings {
            catalog, keymap, ..
        } = self
            .bindings
            .as_ref()
            .expect("Help can only open from an installed binding catalog");
        let (scopes, mode) = key_context(
            &self.identities,
            self.prompt.as_ref(),
            None,
            context.scopes,
            context.mode,
        );
        let title_scope = context
            .focused_scope
            .filter(|scope| scopes.contains(scope))
            .or_else(|| scopes.last().copied())
            .unwrap_or_else(|| self.identities.intern_scope("global"));
        let title = keymap.scope_label_id(title_scope).map_or_else(
            || self.identities.scope_name(title_scope).to_string(),
            str::to_owned,
        );
        self.help = Some(OpenHelp {
            page: Help::new(
                catalog,
                keymap,
                CommandContext {
                    surface: self.surface,
                    scopes: &scopes,
                    buffer_kind: context.command_buffer_kind,
                },
                mode,
                &title,
            ),
            suspended: self.prompt.take(),
        });
    }

    fn dispatch(
        &mut self,
        invocation: CommandInvocation,
        context: KeyContext<'_>,
        width: u16,
        height: u16,
    ) -> Result<ClientInput> {
        let catalog = &self.bindings.as_ref().unwrap().catalog;
        let native = match catalog.implementation(&invocation.name) {
            Some(BindingCommand::Native) => Some(invocation.name.as_str()),
            Some(BindingCommand::Request(HostRequest::Action { name, .. })) => Some(name.as_str()),
            _ => None,
        };
        if native == Some("help") {
            self.open_help(&context);
            return Ok(ClientInput::Consumed);
        }
        if let Some(Prompt {
            kind: PromptKind::Picker(picker),
            error,
            ..
        }) = &mut self.prompt
            && (picker.preview.active() || native == Some("code-action.preview"))
        {
            return code_actions::preview_command(
                picker,
                error,
                &mut self.next_preview_id,
                native,
                width,
                height,
            );
        }
        if let Some(command) = native
            && OpenHelp::dispatch(&mut self.help, &mut self.prompt, command, height)
        {
            return Ok(ClientInput::Consumed);
        }
        match native {
            Some("command-prompt") => {
                self.clear_pending_theme_preview();
                let command_buffer_kind = if self.help_focused() {
                    None
                } else {
                    context.command_buffer_kind.map(str::to_owned)
                };
                let (scopes, _) = key_context(
                    &self.identities,
                    None,
                    self.help.as_ref(),
                    context.scopes,
                    context.mode,
                );
                self.prompt = Some(Prompt {
                    command_surface: self.surface,
                    command_scopes: scopes.into_owned(),
                    command_buffer_kind,
                    ..Prompt::default()
                });
            }
            Some("prompt.cancel")
                if self
                    .prompt
                    .as_ref()
                    .is_some_and(|p| !matches!(p.kind, PromptKind::Command)) =>
            {
                return Ok(self.prompt_event(PromptEvent::Cancel));
            }
            Some("prompt.submit")
                if self
                    .prompt
                    .as_ref()
                    .is_some_and(|p| !matches!(p.kind, PromptKind::Command)) =>
            {
                return Ok(self.prompt_event(PromptEvent::Submit));
            }
            Some("prompt.cancel") if self.prompt.is_some() => self.prompt = None,
            Some("prompt.submit") if self.prompt.is_some() => {
                return match self.prompt.take().unwrap().submit(catalog, width, height)? {
                    ClientInput::Command(command) => self.dispatch(command, context, width, height),
                    input => Ok(input),
                };
            }
            Some(command)
                if self
                    .prompt
                    .as_mut()
                    .is_some_and(|prompt| prompt.edit(command, catalog, width)) =>
            {
                return Ok(self.prompt_event(PromptEvent::Changed));
            }
            _ => return Ok(ClientInput::Command(invocation)),
        }
        Ok(ClientInput::Consumed)
    }

    pub(super) fn mouse(&mut self, event: &MouseEvent, width: u16, height: u16) -> bool {
        let Some(prompt) = &mut self.prompt else {
            self.prefix.clear();
            self.matching.reset();
            return self
                .help
                .as_mut()
                .is_some_and(|help| help.page.mouse(event, height));
        };
        if !matches!(prompt.kind, PromptKind::Command)
            || !matches!(event.kind, MouseKind::Press | MouseKind::DoubleClick)
            || (height > 0 && event.row == height - 1 && event.column < width)
        {
            return true;
        }
        let catalog = &self.bindings.as_ref().unwrap().catalog;
        let grid = prompt.grid(catalog, width, height);
        match grid.hit(event.column.into(), event.row.into(), width.into()) {
            Some(Some(index)) => {
                prompt.completion = Some(grid.complete(&mut prompt.text, index));
                prompt.cursor = prompt.text.len();
                true
            }
            Some(None) => true,
            None => {
                self.reset_input();
                self.help
                    .as_mut()
                    .is_some_and(|help| help.page.mouse(event, height))
            }
        }
    }

    pub(super) fn render(&self, frame: &mut Frame, context: &KeyContext<'_>) {
        let Some(
            bindings @ Bindings {
                catalog, keymap, ..
            },
        ) = &self.bindings
        else {
            return;
        };
        if let Some(help) = &self.help {
            let editing = self.prompt.as_ref().and_then(|prompt| match prompt.kind {
                PromptKind::HelpFilter { kind, .. } => Some((kind, prompt.text.as_str())),
                _ => None,
            });
            help.page.render(frame, editing);
        }
        if let Some(prompt) = &self.prompt {
            prompt.render(bindings, frame);
        } else if !self.prefix.keys.is_empty() {
            let (scopes, mode) = key_context(
                &self.identities,
                self.prompt.as_ref(),
                self.help.as_ref(),
                context.scopes,
                context.mode,
            );
            let target = if self.help_focused() {
                None
            } else {
                context.prefix_target
            };
            let Some(original) = self
                .prefix
                .matching_scopes(&self.matching, target, &scopes, mode)
            else {
                return;
            };
            if keymap.synchronize_ids(&mut self.matching.clone(), original, mode) {
                return;
            }
            let mut bindings = keymap.effective_bindings_ids(&scopes, mode);
            if original != scopes.as_ref() {
                let previous = keymap.effective_bindings_ids(original, mode);
                bindings.retain(|binding| {
                    binding.keys.starts_with(&self.prefix.keys) && previous.contains(binding)
                });
            }
            let title = context
                .hint_group
                .filter(|(_, group)| {
                    self.prefix.contextual()
                        && bindings
                            .iter()
                            .filter(|binding| binding.keys.starts_with(&self.prefix.keys))
                            .all(|binding| group.contains(&binding.scope))
                })
                .map_or_else(|| self.prefix.keys.join(" "), |(title, _)| title.to_owned());
            let entries = binding_entries(
                &catalog.commands,
                bindings,
                CommandContext {
                    surface: self.surface,
                    scopes: &scopes,
                    buffer_kind: if self.help_focused() {
                        None
                    } else {
                        context.command_buffer_kind
                    },
                },
                &self.prefix.keys,
            );
            if render_key_hints(&mut frame.rows, frame.width.into(), &title, &entries)
                || !self.prefix.contextual()
            {
                frame.cursor = None;
            }
        }
    }
}
