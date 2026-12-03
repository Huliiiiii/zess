use std::{collections::HashMap, time::Instant};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use zess_filter::{Case, Filter, Query};
use zess_plugin::{BindingCatalog, CommandCount};
use zess_protocol::SessionId;
use zess_ui::{DisplayRow, Frame, MouseEvent, TextStyle};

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

pub struct SessionMenuEntry {
    pub id: SessionId,
    pub label: String,
}

pub struct SessionMenuEntries {
    pub rows: Vec<SessionMenuEntry>,
    pub preferred: Option<SessionId>,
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
        selected: Option<&SessionId>,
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
            pages: Pages::local_items(KIND, "Zess Session Manager", OPEN),
            editor,
            statuslines: Statuslines::default(),
            rows: Vec::new(),
            count: CommandCount::default(),
            filter: Filter::default(),
            prompt: None,
        }
    }

    fn publish(&mut self, preferred: Option<&SessionId>) {
        let rows = self
            .rows
            .iter()
            .filter(|row| self.filter.is_match(&row.label))
            .map(|row| DisplayRow {
                id: row.id.0.clone(),
                text: row.label.clone(),
                ..DisplayRow::default()
            })
            .collect();
        self.pages
            .publish_local_items(rows, preferred.map(|id| id.0.as_str()));
    }

    pub(super) fn frame(
        &mut self,
        width: u16,
        height: u16,
        styles: HashMap<String, TextStyle>,
        mouse: bool,
    ) -> Frame {
        self.pages.resize(width, self.editor.source_height(height));
        if let Some(update) = self.menu.update() {
            let preferred = update.preferred;
            self.rows = update.rows;
            self.publish(preferred.as_ref());
        }
        let status = self.menu.status();
        let mut frame = Frame {
            width,
            height: self.editor.source_height(height),
            styles,
            status: if !status.is_empty() {
                status.into()
            } else if self.rows.is_empty() {
                "No sessions".into()
            } else if self.pages.primary_item().is_none() {
                "No matching sessions".into()
            } else {
                String::new()
            },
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
        let selected = self.pages.primary_item();
        let selected = self
            .rows
            .iter()
            .find(|row| Some(row.id.0.as_str()) == selected);
        let action = self.menu.command(command, selected.map(|row| &row.id))?;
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
            "data.filter" => {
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
            "session.manager.create" | "session-manager.create" => SessionMenuCommand::Create,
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
    styles: HashMap<String, TextStyle>,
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
