use std::{
    collections::HashMap,
    fmt::{self, Write as _},
    ops::Range,
    time::Instant,
};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_filter::{Case, Filter, Query};
use zess_plugin::{
    BindingCatalog, CommandCount, ConfirmationAction, ConfirmationKeys, DataCommand, KeyScopeId,
    ModeId,
};
use zess_protocol::SessionStatus;
use zess_ui::{
    DisplayCell, DisplayRow, Frame, KeyLabel, Span, TextStyle, fit_matches, fitting_prefix,
};

use crate::{
    ClickTracker, ConnectionFactory, ConnectionPage, EVENT_POLL_INTERVAL, ReceivedInput,
    TerminalIo,
    confirmation::{confirmation_action, drain_confirmation_input, render_confirmation},
    editor::{
        ClientEditor, ClientInput, KeyContext, PromptEvent,
        filter::{FilterExit, FilterTarget},
    },
    encode_key,
    pages::{ItemAnchors, PageMouseHit, Pages},
    render,
    statusline::Statuslines,
    workbench::page_count_digit,
};

const KIND: &str = "session-manager";
const OPEN: &str = "session.manager.attach";
const CREATE: &str = "session.manager.create";
const FILTER: &str = "data.filter";

pub struct SessionMenuEntry {
    /// Stable selection identity assigned by the menu provider.
    pub id: String,
    pub name: Option<String>,
    pub workspace: String,
    pub host: String,
    pub state: SessionMenuEntryState,
}

pub enum SessionMenuEntryState {
    Cached { current: bool },
    Current { dirty: bool },
    Other { dirty: bool, attached: bool },
}

impl SessionMenuEntry {
    fn state_labels(&self) -> impl Iterator<Item = &'static str> {
        let labels = match self.state {
            SessionMenuEntryState::Cached { .. } => [Some("cached"), None],
            SessionMenuEntryState::Current { dirty } => {
                [Some("current"), dirty.then_some("unsaved")]
            }
            SessionMenuEntryState::Other { dirty, attached } => {
                [dirty.then_some("unsaved"), attached.then_some("attached")]
            }
        };
        labels.into_iter().flatten()
    }

    fn matches(&self, filter: &Filter) -> bool {
        filter.is_empty()
            || [
                self.name.as_deref(),
                Some(&self.workspace),
                Some(&self.host),
            ]
            .into_iter()
            .flatten()
            .any(|field| filter.is_match(field))
            || self.state_labels().any(|label| filter.is_match(label))
    }
}

fn field_spans(filter: &Filter, text: &str, visible: Range<usize>, width: usize) -> Vec<Span> {
    let matches = filter
        .match_ranges(text)
        .into_iter()
        .filter_map(|matched| {
            let start = matched.start.max(visible.start);
            let end = matched.end.min(visible.end);
            if start >= end {
                return None;
            }

            let visible_start = start - visible.start;
            let visible_end = end - visible.start;
            Some(visible_start..visible_end)
        })
        .collect::<Vec<_>>();
    fit_matches(&text[visible], "", width, &matches)
}

#[derive(Default)]
struct MatchedLabel {
    text: String,
    matches: Vec<Range<usize>>,
}

impl MatchedLabel {
    fn extend(&mut self, spans: Vec<Span>) {
        for span in spans {
            let start = self.text.len();
            self.text.push_str(&span.text);
            if !span.style.is_empty() {
                self.matches.push(start..self.text.len());
            }
        }
    }

    fn session_field(&mut self, filter: &Filter, text: &str, width: usize) {
        if text.width() <= width || width == 0 {
            self.extend(field_spans(filter, text, 0..text.len(), width));
            return;
        }
        let (end, used) = fitting_prefix(std::iter::once(text), width - 1);
        self.extend(field_spans(filter, text, 0..end, used));
        self.text.push('…');
        self.text.extend(std::iter::repeat_n(' ', width - used - 1));
    }

    fn workspace(&mut self, filter: &Filter, path: &str, width: usize) {
        let path_width = path.width();
        if path_width <= width {
            self.extend(field_spans(filter, path, 0..path.len(), path_width));
            return;
        }
        let Some(width) = width.checked_sub(1) else {
            return;
        };
        let mut remaining = width;
        let mut start = path.len();
        for (index, grapheme) in path.grapheme_indices(true).rev() {
            let Some(space) = remaining.checked_sub(grapheme.width()) else {
                break;
            };
            remaining = space;
            start = index;
        }
        self.text.push('…');
        self.extend(field_spans(
            filter,
            path,
            start..path.len(),
            width - remaining,
        ));
    }
}

pub struct SessionMenuEntries {
    pub rows: Vec<SessionMenuEntry>,
    pub preferred: Option<String>,
}

pub enum SessionMenuCommand<'a> {
    Attach(&'a str),
    Create(Option<&'a str>),
    Stop(&'a str),
    Restart(&'a str),
    Refresh(Option<&'a str>),
    Submit(&'a str),
    Confirm,
    Cancel,
}

pub enum SessionMenuAction {
    Continue,
    Close,
    Switch(Box<dyn ConnectionFactory>),
    Prompt {
        label: String,
        text: String,
    },
    Confirm {
        question: String,
        warning: Option<String>,
    },
}

pub trait SessionMenu {
    fn poll(&mut self) -> Option<SessionMenuEntries>;
    fn status(&self) -> &str;
    fn update(&mut self, command: SessionMenuCommand<'_>) -> Result<SessionMenuAction>;
    fn connection_prompt(&mut self) -> Option<&mut ConnectionPage> {
        None
    }
    fn cancel_operation(&mut self) {}
}

struct SessionList {
    pages: Pages,
    rows: Vec<SessionMenuEntry>,
    width: usize,
    filter: Filter,
    filter_checkpoint: Option<(Filter, ItemAnchors)>,
}

impl SessionList {
    fn new() -> Self {
        Self {
            pages: Pages::local_items(KIND, "Session Manager", OPEN),
            rows: Vec::new(),
            width: 0,
            filter: Filter::default(),
            filter_checkpoint: None,
        }
    }

    fn publish(&mut self, preferred: Option<&str>) {
        let host_width = self
            .rows
            .iter()
            .map(|row| row.host.width())
            .max()
            .unwrap_or_default();
        let name_width = self
            .rows
            .iter()
            .filter_map(|row| row.name.as_deref())
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or_default();
        let state_width = self
            .rows
            .iter()
            .map(|row| {
                row.state_labels()
                    .map(|label| label.len() + 1)
                    .sum::<usize>()
            })
            .max()
            .unwrap_or_default();
        let state_column = state_width > 0 && state_width < self.width / 2;
        let workspace_end = if state_column {
            self.width - state_width - 1
        } else {
            self.width
        };
        let identity_end = if state_column {
            workspace_end
        } else {
            self.width - state_width.min(self.width / 2)
        };
        let identity_fields = usize::from(host_width > 0) + usize::from(name_width > 0);
        let gap = if host_width + name_width + identity_fields * 2 + 8 <= identity_end {
            "  "
        } else {
            " "
        };
        let identity_width = identity_end.saturating_sub(identity_fields * gap.len() + 1);
        let host_width =
            host_width.min((identity_width / 2).max(identity_width.saturating_sub(name_width)));
        let name_width = name_width.min(identity_width - host_width);
        let mut rows = Vec::new();
        for row in self.rows.iter().filter(|row| row.matches(&self.filter)) {
            let mut label = MatchedLabel::default();
            if host_width > 0 {
                label.session_field(&self.filter, &row.host, host_width);
                label.text.push_str(gap);
            }
            if name_width > 0 {
                label.session_field(&self.filter, row.name.as_deref().unwrap_or(""), name_width);
                label.text.push_str(gap);
            }
            let mut states = Vec::new();
            for state in row.state_labels() {
                if !states.is_empty() {
                    states.push(Span {
                        base_style: None,
                        style: String::new(),
                        text: " ".into(),
                    });
                }
                states.extend(field_spans(
                    &self.filter,
                    state,
                    0..state.len(),
                    state.len(),
                ));
            }
            let mut cells = Vec::new();
            if state_column {
                cells.push(DisplayCell { spans: states });
            } else if !states.is_empty() {
                label.extend(states);
                label.text.push_str("  ");
            }
            let workspace_width = workspace_end.saturating_sub(label.text.width());
            label.workspace(&self.filter, &row.workspace, workspace_width);
            rows.push(DisplayRow {
                id: row.id.clone(),
                text: label.text,
                matches: label.matches,
                cells,
                ..DisplayRow::default()
            });
        }
        self.pages.publish_local_items(rows, preferred);
    }
}

impl FilterTarget for SessionList {
    fn begin_filter(&mut self) -> Query {
        self.filter_checkpoint = Some((self.filter.clone(), self.pages.item_anchors()));
        self.filter.query().clone()
    }

    fn set_filter(&mut self, query: &Query) -> Result<()> {
        if query == self.filter.query() {
            return Ok(());
        }
        self.filter = Filter::compile(query, Case::Insensitive)?;
        self.publish(None);
        Ok(())
    }

    fn finish_filter(&mut self, exit: FilterExit) {
        let checkpoint = self.filter_checkpoint.take();
        if let (FilterExit::Cancel, Some((filter, anchors))) = (exit, checkpoint) {
            self.filter = filter;
            self.publish(None);
            self.pages.restore_item_anchors(anchors);
        }
    }
}

enum Prompt {
    Filter,
    Operation,
    Confirm {
        question: String,
        warning: Option<String>,
    },
}

pub(super) struct SessionManagerLayer {
    menu: Box<dyn SessionMenu>,
    list: SessionList,
    editor: ClientEditor,
    scopes: [KeyScopeId; 4],
    statuslines: Statuslines,
    count: CommandCount,
    prompt: Option<Prompt>,
}

impl SessionManagerLayer {
    pub(super) fn new(menu: Box<dyn SessionMenu>, catalog: BindingCatalog) -> Self {
        let list = SessionList::new();
        let identities = list.pages.identities();
        let scopes = [
            identities.intern_scope("global"),
            KeyScopeId::FILTER_LIST,
            identities.intern_scope("data"),
            identities.intern_scope(KIND),
        ];
        let mut editor = ClientEditor::session_manager();
        editor.set_catalog(catalog, identities.clone());
        Self {
            menu,
            list,
            editor,
            scopes,
            statuslines: Statuslines::default(),
            count: CommandCount::default(),
            prompt: None,
        }
    }

    fn status(&self) -> String {
        let status = self.menu.status();
        if !status.is_empty() {
            return status.into();
        }
        let selected = self.list.pages.primary_item();
        let mut status = if self.list.rows.is_empty() {
            "No sessions".into()
        } else if selected.is_none() {
            "No matching sessions".into()
        } else {
            String::new()
        };
        let context = KeyContext {
            scopes: &self.scopes,
            mode: self.list.pages.mode().unwrap_or(ModeId::NORMAL),
            command_buffer_kind: None,
            focused_scope: None,
            prefix_target: None,
            hint_group: None,
        };
        let (command, label) = match self
            .list
            .rows
            .iter()
            .find(|row| Some(row.id.as_str()) == selected)
            .map(|row| &row.state)
        {
            Some(
                SessionMenuEntryState::Cached { current: false }
                | SessionMenuEntryState::Other { .. },
            ) => (OPEN, "switch"),
            Some(
                SessionMenuEntryState::Cached { current: true }
                | SessionMenuEntryState::Current { .. },
            ) => (CREATE, "create"),
            None if self.list.rows.is_empty() => (CREATE, "create"),
            None => (FILTER, "edit filter"),
        };
        let mut append = |text: fmt::Arguments<'_>| {
            if status.is_empty() {
                status.write_fmt(text).unwrap();
                return;
            }

            let width = status.width();
            let end = status.len();
            status.push_str("  ");
            let start = status.len();
            status.write_fmt(text).unwrap();
            if width + 2 + status[start..].width() > self.list.width {
                status.truncate(end);
            }
        };
        if let Some(key) = self.editor.command_key(&context, command) {
            append(format_args!("{} {label}", KeyLabel(&key)));
        }
        if !self.list.filter.is_empty() {
            append(format_args!("Filter: {}", self.list.filter.query().text));
        }
        if command != FILTER
            && !self.list.rows.is_empty()
            && let Some(key) = self.editor.command_key(&context, FILTER)
        {
            append(format_args!("{} filter", KeyLabel(&key)));
        }
        status
    }

    pub(super) const fn confirming(&self) -> bool {
        matches!(self.prompt, Some(Prompt::Confirm { .. }))
    }

    pub(super) fn update(&mut self, width: u16, height: u16) {
        self.list
            .pages
            .resize(width, self.editor.source_height(height));
        let width_changed = self.list.width != usize::from(width);
        self.list.width = usize::from(width);
        if let Some(update) = self.menu.poll() {
            self.list.rows = update.rows;
            self.list.publish(update.preferred.as_deref());
        } else if width_changed {
            self.list.publish(None);
        }
    }

    pub(super) fn frame(
        &mut self,
        width: u16,
        height: u16,
        styles: HashMap<String, TextStyle>,
        mouse: bool,
        keys: Option<&ConfirmationKeys>,
    ) -> Frame {
        let mut frame = Frame {
            width,
            height: self.editor.source_height(height),
            styles,
            status: self.status(),
            mouse_enabled: mouse,
            ..Frame::default()
        };
        self.statuslines.begin_frame(Instant::now());
        self.list
            .pages
            .render(&mut frame, None, &mut self.statuslines, true);
        self.statuslines.finish_frame();
        frame.height = height;
        self.editor.render(
            &mut frame,
            &KeyContext {
                scopes: &self.scopes,
                mode: self.list.pages.mode().unwrap_or(ModeId::NORMAL),
                command_buffer_kind: None,
                focused_scope: None,
                prefix_target: None,
                hint_group: None,
            },
        );
        if let Some(Prompt::Confirm { question, warning }) = &self.prompt {
            let keys = keys.unwrap_or_else(|| self.editor.confirmation_keys());
            frame.status = render_confirmation(&mut frame, keys, question, warning.as_deref());
        } else if let Some(page) = self.menu.connection_prompt() {
            frame = page.frame(width, height, Some(&frame));
            frame.mouse_enabled = false;
        }
        frame
    }

    fn apply(&mut self, action: SessionMenuAction) -> SessionMenuAction {
        match action {
            SessionMenuAction::Prompt { label, text } => {
                self.prompt = Some(Prompt::Operation);
                self.editor
                    .open_prompt(label, text, &["global".into()], None);
            }
            SessionMenuAction::Confirm { question, warning } => {
                self.prompt = Some(Prompt::Confirm { question, warning });
            }
            action => return action,
        }
        SessionMenuAction::Continue
    }

    fn prompt_event(&mut self, event: PromptEvent) -> Result<SessionMenuAction> {
        match self.prompt.as_mut() {
            Some(Prompt::Filter) => {
                if self.editor.filter_prompt_event(&mut self.list, event) {
                    self.prompt = None;
                }
            }
            Some(Prompt::Operation) => {
                let command = match event {
                    PromptEvent::Changed => return Ok(SessionMenuAction::Continue),
                    PromptEvent::Submit => self.editor.prompt_text().to_owned(),
                    PromptEvent::Cancel => {
                        self.prompt = None;
                        self.editor.reset_input();
                        return self.menu.update(SessionMenuCommand::Cancel);
                    }
                };
                self.prompt = None;
                self.editor.reset_input();
                return self.menu.update(SessionMenuCommand::Submit(&command));
            }
            Some(Prompt::Confirm { .. }) | None => {}
        }
        Ok(SessionMenuAction::Continue)
    }

    fn command(&mut self, name: &str, typed: bool) -> Result<SessionMenuAction> {
        if let Some(digit) = page_count_digit(name) {
            self.count.push(digit);
            return Ok(SessionMenuAction::Continue);
        }
        let count = std::mem::take(&mut self.count).value().unwrap_or(1);
        let selected = self.list.pages.primary_item();
        let command = match name {
            "quit" if typed => return Ok(SessionMenuAction::Close),
            OPEN => selected.map(SessionMenuCommand::Attach),
            "session.manager.stop" => selected.map(SessionMenuCommand::Stop),
            "session.manager.restart" => selected.map(SessionMenuCommand::Restart),
            CREATE => Some(SessionMenuCommand::Create(selected)),
            _ => match DataCommand::parse(name) {
                Some(DataCommand::Refresh) => Some(SessionMenuCommand::Refresh(selected)),
                Some(DataCommand::Filter) => {
                    let query = self.list.begin_filter();
                    self.editor.open_filter_prompt(query);
                    self.prompt = Some(Prompt::Filter);
                    None
                }
                Some(command) => {
                    self.list.pages.data_command(command, count);
                    None
                }
                None if typed => anyhow::bail!("Command is unavailable in Session Manager: {name}"),
                None => None,
            },
        };
        match command {
            Some(command) => self.menu.update(command),
            None => Ok(SessionMenuAction::Continue),
        }
    }

    pub(super) fn event(
        &mut self,
        event: ReceivedInput,
        width: u16,
        height: u16,
        scroll_lines: usize,
        keys: Option<&ConfirmationKeys>,
    ) -> Result<SessionMenuAction> {
        let action = self.handle_input(event, width, height, scroll_lines, keys)?;
        Ok(self.apply(action))
    }

    fn handle_input(
        &mut self,
        event: ReceivedInput,
        width: u16,
        height: u16,
        scroll_lines: usize,
        keys: Option<&ConfirmationKeys>,
    ) -> Result<SessionMenuAction> {
        if self.confirming() {
            let ReceivedInput::Key(key) = event else {
                return Ok(SessionMenuAction::Continue);
            };
            let keys = keys.unwrap_or_else(|| self.editor.confirmation_keys());
            let command = match confirmation_action(keys, key) {
                Some(ConfirmationAction::Confirm) => SessionMenuCommand::Confirm,
                Some(ConfirmationAction::Cancel) => SessionMenuCommand::Cancel,
                None => return Ok(SessionMenuAction::Continue),
            };
            self.prompt = None;
            return self.menu.update(command);
        }
        if let Some(page) = self.menu.connection_prompt() {
            match event {
                ReceivedInput::Key(key)
                    if key.code == KeyCode::Esc
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)) =>
                {
                    self.menu.cancel_operation();
                }
                ReceivedInput::Key(key) => {
                    page.event(&Event::Key(key));
                }
                ReceivedInput::Paste(text) => {
                    page.event(&Event::Paste(text));
                }
                _ => {}
            }
            return Ok(SessionMenuAction::Continue);
        }
        match event {
            ReceivedInput::Key(key) => {
                let Some(key) = encode_key(key) else {
                    return Ok(SessionMenuAction::Continue);
                };
                if !self.editor.prompt_active()
                    && !self.editor.help_focused()
                    && self.list.pages.feed_key(&key)
                {
                    return Ok(SessionMenuAction::Continue);
                }
                let typed = self.editor.command_prompt_active();
                let mode = self.list.pages.mode().unwrap_or(ModeId::NORMAL);
                let input = self.editor.handle_key(
                    &key,
                    KeyContext {
                        scopes: &self.scopes,
                        mode,
                        command_buffer_kind: None,
                        focused_scope: None,
                        prefix_target: None,
                        hint_group: None,
                    },
                    width,
                    height,
                )?;
                match input {
                    ClientInput::Command(command) => return self.command(&command.name, typed),
                    ClientInput::Prompt(event) => return self.prompt_event(event),
                    ClientInput::CancelledKeySequence => self.count = CommandCount::default(),
                    _ => {}
                }
            }
            ReceivedInput::Paste(text) => {
                if self.editor.paste(&text) && self.editor.external_prompt() {
                    return self.prompt_event(PromptEvent::Changed);
                }
            }
            ReceivedInput::Mouse(event) => {
                if !self.editor.mouse(&event, width, height)
                    && let Some(PageMouseHit::Command(name)) =
                        self.list.pages.mouse(&event, scroll_lines)
                {
                    return self.command(&name, false);
                }
            }
            ReceivedInput::Resize(..) => {}
        }
        Ok(SessionMenuAction::Continue)
    }
}

pub fn run_session_manager(
    menu: Box<dyn SessionMenu>,
    terminal: &mut impl TerminalIo,
    catalog: BindingCatalog,
    styles: &HashMap<String, TextStyle>,
    mouse: bool,
    scroll_lines: usize,
) -> Result<SessionMenuAction> {
    let mut layer = SessionManagerLayer::new(menu, catalog);
    let mut presented = None;
    let mut clicks = ClickTracker::default();
    let mut previous = None;
    let mut notice = None;
    loop {
        let (width, height) = terminal.size()?;
        layer.update(width, height);
        let frame = layer.frame(width, height, styles.clone(), mouse, None);
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if previous.as_ref() != Some(&frame) || notice.is_some() {
            render(
                terminal.writer(),
                &frame,
                width,
                height,
                notice.as_ref(),
                &mut presented,
            )?;
            previous = Some(frame);
        }
        let Some(event) = terminal.poll_event(EVENT_POLL_INTERVAL)? else {
            continue;
        };
        if matches!(event, Event::Mouse(_)) && !terminal.mouse_capture() {
            continue;
        }
        if notice.take().is_some() {
            previous = None;
        }
        let Some(event) = clicks.receive(event) else {
            continue;
        };
        let confirming = layer.confirming();
        match layer.event(event, width, height, scroll_lines, None) {
            Ok(SessionMenuAction::Continue) => {}
            Ok(action) => return Ok(action),
            Err(error) => notice = Some(SessionStatus::from_error(&error)),
        }
        if !confirming && layer.confirming() {
            drain_confirmation_input(terminal)?;
        }
    }
}
