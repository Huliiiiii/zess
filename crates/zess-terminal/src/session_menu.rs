use std::{collections::HashMap, time::Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_filter::{Case, Filter, Query};
use zess_plugin::{BindingCatalog, CommandCount};
use zess_ui::{DisplayCell, DisplayRow, Frame, MouseEvent, Span, TextStyle, fit, fitting_prefix};

use crate::{
    ClickTracker, ConnectionFactory, ConnectionPage, EVENT_POLL_INTERVAL, TerminalIo,
    editor::{ClientEditor, ClientInput, KeyContext, PromptEvent},
    encode_key,
    pages::{PageMouseHit, Pages},
    render,
    statusline::Statuslines,
    workbench::page_count_digit,
};

const KIND: &str = "session-manager";
const SCOPES: &[&str] = &["global", "data", KIND];
const OPEN: &str = "session.manager.attach";
const CREATE: &str = "session.manager.create";
const FILTER: &str = "data.filter";

pub struct SessionMenuEntry {
    /// Stable selection identity assigned by the menu provider.
    pub id: String,
    pub name: Option<String>,
    pub workspace: String,
    pub host: String,
    pub current: bool,
    pub dirty: bool,
    pub attached: bool,
    pub stale: bool,
}

impl SessionMenuEntry {
    fn state_labels(&self) -> impl Iterator<Item = &'static str> {
        let labels = if self.stale {
            [Some("cached"), None, None]
        } else {
            [
                self.current.then_some("current"),
                self.dirty.then_some("unsaved"),
                (self.attached && !self.current).then_some("attached"),
            ]
        };
        labels.into_iter().flatten()
    }

    fn matches(&self, filter: &Filter) -> bool {
        [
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

fn session_field(text: &str, width: usize) -> String {
    if text.width() <= width || width == 0 {
        return fit(text, width);
    }
    let (end, _) = fitting_prefix(std::iter::once(text), width - 1);
    fit(&format!("{}…", &text[..end]), width)
}

fn workspace_label(path: &str, width: usize) -> String {
    if path.width() <= width {
        return path.to_owned();
    }
    let Some(width) = width.checked_sub(1) else {
        return String::new();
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
    format!("…{}", &path[start..])
}

pub struct SessionMenuEntries {
    pub rows: Vec<SessionMenuEntry>,
    pub preferred: Option<String>,
}

pub enum SessionMenuCommand<'a> {
    Attach,
    Create,
    Stop,
    Restart,
    Refresh,
    Submit(&'a str),
    Cancel,
}

pub enum SessionMenuAction {
    Continue,
    Close,
    Switch(Box<dyn ConnectionFactory>),
    Prompt {
        label: String,
        text: String,
        confirm: bool,
    },
}

pub trait SessionMenu {
    fn update(&mut self) -> Option<SessionMenuEntries>;
    fn status(&self) -> &str;
    fn command(
        &mut self,
        command: SessionMenuCommand<'_>,
        selected: Option<&str>,
    ) -> Result<SessionMenuAction>;
    fn connection_prompt(&mut self) -> Option<&mut ConnectionPage> {
        None
    }
    fn cancel_operation(&mut self) {}
}

enum Prompt {
    Filter(Filter),
    Operation { confirm: bool },
}

pub(super) struct SessionManagerLayer {
    menu: Box<dyn SessionMenu>,
    pages: Pages,
    editor: ClientEditor,
    statuslines: Statuslines,
    rows: Vec<SessionMenuEntry>,
    width: usize,
    count: CommandCount,
    filter: Filter,
    prompt: Option<Prompt>,
}

impl SessionManagerLayer {
    pub(super) fn new(menu: Box<dyn SessionMenu>, catalog: BindingCatalog) -> Self {
        let mut editor = ClientEditor::session_manager();
        editor.set_catalog(catalog);
        Self {
            menu,
            pages: Pages::local_items(KIND, "Session Manager", OPEN),
            editor,
            statuslines: Statuslines::default(),
            rows: Vec::new(),
            width: 0,
            count: CommandCount::default(),
            filter: Filter::default(),
            prompt: None,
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
        let rows = self
            .rows
            .iter()
            .filter(|row| row.matches(&self.filter))
            .map(|row| {
                let mut text = String::new();
                if host_width > 0 {
                    text.push_str(&session_field(&row.host, host_width));
                    text.push_str(gap);
                }
                if name_width > 0 {
                    text.push_str(&session_field(
                        row.name.as_deref().unwrap_or(""),
                        name_width,
                    ));
                    text.push_str(gap);
                }
                let states = row.state_labels().collect::<Vec<_>>().join(" ");
                let mut cells = Vec::new();
                if state_column {
                    cells.push(DisplayCell {
                        spans: vec![Span {
                            base_style: None,
                            style: String::new(),
                            text: states,
                        }],
                    });
                } else if !states.is_empty() {
                    text.push_str(&states);
                    text.push_str("  ");
                }
                let workspace_width = workspace_end.saturating_sub(text.width());
                text.push_str(&workspace_label(&row.workspace, workspace_width));
                DisplayRow {
                    id: row.id.clone(),
                    text,
                    cells,
                    ..DisplayRow::default()
                }
            })
            .collect();
        self.pages.publish_local_items(rows, preferred);
    }

    fn status(&self) -> String {
        let status = self.menu.status();
        if !status.is_empty() {
            return status.into();
        }
        let selected = self.pages.primary_item();
        let mut status = if self.rows.is_empty() {
            "No sessions".into()
        } else if selected.is_none() {
            "No matching sessions".into()
        } else {
            String::new()
        };
        let context = KeyContext {
            scopes: SCOPES,
            mode: self.pages.mode().unwrap_or("normal"),
            command_buffer_kind: None,
        };
        let (command, label) = match self
            .rows
            .iter()
            .find(|row| Some(row.id.as_str()) == selected)
        {
            Some(row) if !row.current => (OPEN, "switch"),
            Some(_) => (CREATE, "create"),
            None if self.rows.is_empty() => (CREATE, "create"),
            None => (FILTER, "edit filter"),
        };
        let mut append = |text: &str| {
            if status.is_empty() {
                status.push_str(text);
            } else if status.width() + 2 + text.width() <= self.width {
                status.push_str("  ");
                status.push_str(text);
            }
        };
        if let Some(key) = self.editor.command_key(&context, command) {
            append(&format!("{key} {label}"));
        }
        if !self.filter.is_empty() {
            append(&format!("Filter: {}", self.filter.query().text));
        }
        if command != FILTER
            && !self.rows.is_empty()
            && let Some(key) = self.editor.command_key(&context, FILTER)
        {
            append(&format!("{key} filter"));
        }
        status
    }

    pub(super) fn frame(
        &mut self,
        width: u16,
        height: u16,
        styles: HashMap<String, TextStyle>,
        mouse: bool,
    ) -> Frame {
        self.pages.resize(width, self.editor.source_height(height));
        let width_changed = self.width != usize::from(width);
        self.width = usize::from(width);
        if let Some(update) = self.menu.update() {
            self.rows = update.rows;
            self.publish(update.preferred.as_deref());
        } else if width_changed {
            self.publish(None);
        }
        let mut frame = Frame {
            width,
            height: self.editor.source_height(height),
            styles,
            status: self.status(),
            mouse_enabled: mouse,
            ..Frame::default()
        };
        self.statuslines.begin_frame(Instant::now());
        self.pages
            .render(&mut frame, None, &mut self.statuslines, true);
        self.statuslines.finish_frame();
        frame.height = height;
        self.editor.render(
            &mut frame,
            &KeyContext {
                scopes: SCOPES,
                mode: self.pages.mode().unwrap_or("normal"),
                command_buffer_kind: None,
            },
        );
        if let Some(page) = self.menu.connection_prompt() {
            frame = page.frame(width, height, Some(&frame));
            frame.mouse_enabled = false;
        }
        frame
    }

    fn menu_command(&mut self, command: SessionMenuCommand<'_>) -> Result<SessionMenuAction> {
        let action = self.menu.command(command, self.pages.primary_item())?;
        if let SessionMenuAction::Prompt {
            label,
            text,
            confirm,
        } = action
        {
            self.prompt = Some(Prompt::Operation { confirm });
            self.editor
                .open_prompt(label, text, vec!["global".into()], None);
            return Ok(SessionMenuAction::Continue);
        }
        Ok(action)
    }

    fn prompt_event(&mut self, event: PromptEvent) -> Result<SessionMenuAction> {
        match self.prompt.as_mut() {
            Some(Prompt::Filter(_)) => match event {
                PromptEvent::Changed => match Filter::compile(
                    &Query {
                        kind: self.editor.query_kind().unwrap_or_default(),
                        text: self.editor.prompt_text().into(),
                    },
                    Case::Insensitive,
                ) {
                    Ok(filter) => {
                        self.filter = filter;
                        self.publish(None);
                    }
                    Err(error) => self.editor.set_prompt_error(error.to_string()),
                },
                PromptEvent::Submit | PromptEvent::Cancel => {
                    if matches!(event, PromptEvent::Cancel)
                        && let Some(Prompt::Filter(previous)) = self.prompt.take()
                    {
                        self.filter = previous;
                        self.publish(None);
                    }
                    self.prompt = None;
                    self.editor.reset_input();
                }
            },
            Some(Prompt::Operation { .. }) => {
                let command = match event {
                    PromptEvent::Changed => return Ok(SessionMenuAction::Continue),
                    PromptEvent::Submit => self.editor.prompt_text().to_owned(),
                    PromptEvent::Cancel => {
                        self.prompt = None;
                        self.editor.reset_input();
                        return self.menu_command(SessionMenuCommand::Cancel);
                    }
                };
                self.prompt = None;
                self.editor.reset_input();
                return self.menu_command(SessionMenuCommand::Submit(&command));
            }
            None => {}
        }
        Ok(SessionMenuAction::Continue)
    }

    fn command(&mut self, name: &str, typed: bool) -> Result<SessionMenuAction> {
        if let Some(digit) = page_count_digit(name) {
            self.count.push(digit);
            return Ok(SessionMenuAction::Continue);
        }
        let count = std::mem::take(&mut self.count).value().unwrap_or(1);
        let command = match name {
            "quit" if typed => return Ok(SessionMenuAction::Close),
            FILTER => {
                self.prompt = Some(Prompt::Filter(self.filter.clone()));
                let query = self.filter.query();
                self.editor.open_prompt(
                    "filter".into(),
                    query.text.clone(),
                    vec!["global".into()],
                    Some(query.kind),
                );
                return Ok(SessionMenuAction::Continue);
            }
            OPEN | "session-manager.attach" => SessionMenuCommand::Attach,
            CREATE | "session-manager.create" => SessionMenuCommand::Create,
            "session.manager.stop" | "session-manager.stop" => SessionMenuCommand::Stop,
            "session.manager.restart" | "session-manager.restart" => SessionMenuCommand::Restart,
            "data.refresh" => SessionMenuCommand::Refresh,
            _ => {
                if name.starts_with("data.") {
                    self.pages.command(name, count);
                } else if typed {
                    anyhow::bail!("Command is unavailable in Session Manager: {name}");
                }
                return Ok(SessionMenuAction::Continue);
            }
        };
        self.menu_command(command)
    }

    pub(super) fn event(
        &mut self,
        event: Event,
        clicks: &mut ClickTracker,
        width: u16,
        height: u16,
        scroll_lines: usize,
    ) -> Result<SessionMenuAction> {
        if let Some(page) = self.menu.connection_prompt() {
            if matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release
                && (key.code == KeyCode::Esc || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL))))
            {
                self.menu.cancel_operation();
            } else {
                page.event(&event);
            }
            return Ok(SessionMenuAction::Continue);
        }
        if !matches!(event, Event::Mouse(_)) {
            *clicks = ClickTracker::default();
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let Some(key) = encode_key(key) else {
                    return Ok(SessionMenuAction::Continue);
                };
                if self.editor.external_prompt()
                    && matches!(self.prompt, Some(Prompt::Operation { confirm: true }))
                {
                    match key.as_str() {
                        "y" => {
                            self.prompt = None;
                            self.editor.reset_input();
                            return self.menu_command(SessionMenuCommand::Submit("y"));
                        }
                        "n" => return self.prompt_event(PromptEvent::Cancel),
                        _ => {}
                    }
                }
                if !self.editor.prompt_active()
                    && !self.editor.help_focused()
                    && self.pages.feed_key(&key)
                {
                    return Ok(SessionMenuAction::Continue);
                }
                let typed = self.editor.command_prompt_active();
                let mode = self.pages.mode().unwrap_or("normal");
                let input = self.editor.handle_key(
                    &key,
                    KeyContext {
                        scopes: SCOPES,
                        mode,
                        command_buffer_kind: None,
                    },
                    width,
                    height,
                )?;
                match input {
                    ClientInput::Command { name, .. } => return self.command(&name, typed),
                    ClientInput::Prompt(event) => return self.prompt_event(event),
                    ClientInput::CancelledKeySequence => self.count = CommandCount::default(),
                    _ => {}
                }
            }
            Event::Paste(text) => {
                if self.editor.paste(&text) && self.editor.external_prompt() {
                    return self.prompt_event(PromptEvent::Changed);
                }
            }
            Event::Mouse(mouse) => {
                if let Some(kind) = clicks.at(mouse.kind, mouse.column, mouse.row, Instant::now()) {
                    let event = MouseEvent {
                        kind,
                        column: mouse.column,
                        row: mouse.row,
                    };
                    if !self.editor.mouse(&event, width, height)
                        && let Some(PageMouseHit::Command(name)) =
                            self.pages.mouse(&event, scroll_lines)
                    {
                        return self.command(&name, false);
                    }
                }
            }
            _ => {}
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
        let frame = layer.frame(width, height, styles.clone(), mouse);
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if previous.as_ref() != Some(&frame) || notice.is_some() {
            render(
                terminal.writer(),
                &frame,
                width,
                height,
                notice.as_deref(),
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
        match layer.event(event, &mut clicks, width, height, scroll_lines) {
            Ok(SessionMenuAction::Continue) => {}
            Ok(action) => return Ok(action),
            Err(error) => notice = Some(format!("{error:#}")),
        }
    }
}
