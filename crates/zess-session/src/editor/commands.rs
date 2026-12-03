use super::*;
use zess_plugin::{CommandScope, CommandSurface, HunkMotion};
use zess_text::DiagnosticDirection;

macro_rules! native_commands {
    ($kind:ident, $table:ident, { $( $variant:ident => ($id:literal, $description:literal) ),+ $(,)? }) => {
        #[derive(Clone, Copy, PartialEq)]
        pub(super) enum $kind {
            $( $variant, )+
        }

        impl $kind {
            fn parse(id: &str) -> Option<Self> {
                match id {
                    $( $id => Some(Self::$variant), )+
                    _ => None,
                }
            }
        }

        const $table: &[(&str, &str)] = &[
            $( ($id, $description), )+
        ];
    };
}

native_commands!(EditorCommand, EDITOR_COMMANDS, {
    Open => ("open", "Open a file"),
    Write => ("write", "Save the current buffer"),
    WriteQuit => ("write-quit", "Save and close the view"),
    Quit => ("quit", "Close the current view or quit when the last editor pane closes"),
    QuitForce => ("quit!", "Close the view without saving"),
    Exit => ("exit", "Stop the server"),
    New => ("new", "Open a scratch buffer"),
    Vsplit => ("vsplit", "Split vertically"),
    Hsplit => ("hsplit", "Split horizontally"),
    Buffer => ("buffer", "Switch to a buffer"),
    Buffers => ("buffers", "List buffer IDs"),
    BufferNext => ("buffer-next", "Next buffer"),
    BufferPrevious => ("buffer-previous", "Previous buffer"),
    Reload => ("reload", "Discard changes and reload the current file"),
    KeepLocal => ("document.keep-local", "Resolve the conflict using the local document"),
    UseWorkspace => ("document.use-workspace", "Resolve the conflict using the workspace document"),
    SetLanguage => ("set-language", "Set or show the current buffer language"),
    Theme => ("theme", "Set or list session themes"),
    GotoFile => ("text.goto-file", "Open files referenced by the selection or cursor"),
    GotoDefinition => ("text.goto-definition", "Go to definition"),
    ConfigReload => ("config-reload", "Restart plugin scripts"),
    CommandPrompt => ("command-prompt", "Enter a command"),
    SessionManager => ("session.manager.open", "Open Session Manager"),
    AttachSession => ("session.manager.attach", "Attach to selected session"),
    CreateSession => ("session.manager.create", "Create a session"),
    StopSession => ("session.manager.stop", "Stop selected session"),
    RestartSession => ("session.manager.restart", "Restart selected session"),
    WorkspaceSearch => ("workspace.search.open", "Search workspace contents"),
    CloseWorkspaceSearch => ("workspace.search.close", "Close workspace search"),
    Help => ("help", "Show buffer keys"),
    KeySequenceCancel => ("key-sequence-cancel", "Cancel key sequence"),
    FocusLeft => ("focus-left", "Focus left"),
    FocusRight => ("focus-right", "Focus right"),
    FocusUp => ("focus-up", "Focus up"),
    FocusDown => ("focus-down", "Focus down"),
    FocusNext => ("focus-next", "Focus next window"),
    BrowserOpenSource => ("browser.open-source", "Finish browsing and open source"),
});

native_commands!(DataCommand, DATA_COMMANDS, {
    SelectRegister => ("data.select-register", "Choose the register for the next command"),
    Filter => ("data.filter", "Filter items"),
    SelectMode => ("data.select-mode", "Toggle selection mode"),
    Escape => ("data.escape", "Reset selection"),
    CopySelectionDown => ("data.copy-selection-down", "Add next item to selection"),
    KeepPrimary => ("data.keep-primary", "Keep primary selection"),
    SelectAll => ("data.select-all", "Select all items"),
    MoveDown => ("data.move-down", "Move selection down"),
    MoveUp => ("data.move-up", "Move selection up"),
    GotoWord => ("data.goto-word", "Jump to a two-character item label"),
    GotoFirst => ("data.goto-first", "First item"),
    GotoLast => ("data.goto-last", "Last item"),
    PageHalfDown => ("data.page-half-down", "Half-page down"),
    PageHalfUp => ("data.page-half-up", "Half-page up"),
    ExtendLines => ("data.extend-lines", "Extend selection down"),
    Refresh => ("data.refresh", "Refresh buffer"),
});

native_commands!(HelpCommand, HELP_COMMANDS, {
    Pin => ("help.pin", "Keep help in a split"),
    Close => ("help.close", "Close help"),
    ScrollDown => ("help.scroll-down", "Scroll help down"),
    ScrollUp => ("help.scroll-up", "Scroll help up"),
    PageHalfDown => ("help.page-half-down", "Scroll help half-page down"),
    PageHalfUp => ("help.page-half-up", "Scroll help half-page up"),
});

native_commands!(PreviewCommand, PREVIEW_COMMANDS, {
    DiffSearchForward => ("diff.search-forward", "Search diff forward"),
    DiffSearchBackward => ("diff.search-backward", "Search diff backward"),
    DiffSearchNext => ("diff.search-next", "Next diff search match"),
    DiffSearchPrevious => ("diff.search-previous", "Previous diff search match"),
    DiffMoveNext => ("diff.move-next", "Move selection down"),
    DiffMovePrevious => ("diff.move-previous", "Move selection up"),
    DiffGotoFirst => ("diff.goto-first", "First diff line"),
    DiffGotoLast => ("diff.goto-last", "Last diff line"),
    DiffPageHalfDown => ("diff.page-half-down", "Half-page down"),
    DiffPageHalfUp => ("diff.page-half-up", "Half-page up"),
    DiffToggleSelection => ("diff.toggle-selection", "Switch line / hunk selection"),
    DiffRangeSelection => ("diff.range-selection", "Toggle range selection"),
    DiffCancelRangeSelection => ("diff.cancel-range-selection", "Cancel diff range selection"),
    DiffSelectHunk => ("diff.select-hunk", "Select current change block"),
    DiffApplySelection => ("diff.apply-selection", "Stage / unstage selected diff lines"),
    DiffEditSource => ("diff.edit-source", "Edit source at this line"),
    DiffToggleText => ("diff.toggle-text", "Switch between formatted diff and source text"),
    MoveLeft => ("preview.move-left", "Scroll preview left"),
    MoveDown => ("preview.move-down", "Scroll preview down"),
    MoveUp => ("preview.move-up", "Scroll preview up"),
    MoveRight => ("preview.move-right", "Scroll preview right"),
    Focus => ("preview.focus", "Focus preview"),
    OpenSource => ("preview.open-source", "Open preview source"),
    Return => ("preview.return", "Return from preview to its browser"),
});

native_commands!(PromptCommand, PROMPT_COMMANDS, {
    InsertText => ("prompt.insert-text", "Insert text at the prompt cursor"),
    Submit => ("prompt.submit", "Submit prompt"),
    Cancel => ("prompt.cancel", "Cancel prompt"),
    DeleteBackward => ("prompt.delete-backward", "Delete previous character"),
    Clear => ("prompt.clear", "Clear prompt"),
    CompleteNext => ("prompt.complete-next", "Next command completion"),
    CompletePrevious => ("prompt.complete-previous", "Previous command completion"),
    CompleteLeft => ("prompt.complete-left", "Previous command completion"),
    CompleteRight => ("prompt.complete-right", "Next command completion"),
    CompleteUp => ("prompt.complete-up", "Previous completion row"),
    CompleteDown => ("prompt.complete-down", "Next completion row"),
    MoveLeft => ("prompt.move-left", "Move input left"),
    MoveRight => ("prompt.move-right", "Move input right"),
    MoveHome => ("prompt.move-home", "Move to start of input"),
    MoveEnd => ("prompt.move-end", "Move to end of input"),
    DeleteForward => ("prompt.delete-forward", "Delete next character"),
    ToggleGlob => ("prompt.toggle-glob", "Toggle glob matching"),
    ToggleRegex => ("prompt.toggle-regex", "Toggle regex matching"),
});

const COUNT_COMMANDS: &[(u8, &str, &str)] = &[
    (0, "data.count-0", "Append count digit 0"),
    (1, "data.count-1", "Append count digit 1"),
    (2, "data.count-2", "Append count digit 2"),
    (3, "data.count-3", "Append count digit 3"),
    (4, "data.count-4", "Append count digit 4"),
    (5, "data.count-5", "Append count digit 5"),
    (6, "data.count-6", "Append count digit 6"),
    (7, "data.count-7", "Append count digit 7"),
    (8, "data.count-8", "Append count digit 8"),
    (9, "data.count-9", "Append count digit 9"),
];

pub(super) fn command_line_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
    EDITOR_COMMANDS
        .iter()
        .copied()
        .filter(|(id, _)| {
            !matches!(
                *id,
                "command-prompt"
                    | "key-sequence-cancel"
                    | "browser.open-source"
                    | "workspace.search.close"
            )
        })
        .chain(HunkMotion::ALL.map(|motion| (motion.id(), motion.description())))
        .chain(
            DiagnosticDirection::ALL
                .map(|direction| (direction.command(), direction.description())),
        )
}

pub(super) fn command_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
    EDITOR_COMMANDS
        .iter()
        .chain(DATA_COMMANDS)
        .chain(HELP_COMMANDS)
        .chain(PREVIEW_COMMANDS)
        .chain(PROMPT_COMMANDS)
        .chain(TEXT_COMMANDS)
        .copied()
        .chain(HunkMotion::ALL.map(|motion| (motion.id(), motion.description())))
        .chain(
            DiagnosticDirection::ALL
                .map(|direction| (direction.command(), direction.description())),
        )
        .chain(
            COUNT_COMMANDS
                .iter()
                .map(|(_, id, description)| (*id, *description)),
        )
}

#[derive(Clone, Copy)]
pub(super) enum NativeAction {
    Text(TextCommand),
    Prompt(PromptCommand),
    Data(DataCommand),
    Help(HelpCommand),
    Preview(PreviewCommand),
    Hunk(HunkMotion),
    Diagnostic(DiagnosticDirection),
    Count(u8),
    Editor(EditorCommand),
}

impl NativeAction {
    pub(super) fn resolve(name: &str) -> Result<Self> {
        let name = match ALIASES.iter().find(|(alias, _)| *alias == name) {
            Some((_, command)) => command,
            None => name,
        };
        if let Some(command) = TextCommand::parse(name) {
            return Ok(Self::Text(command));
        }
        if let Some(command) = PromptCommand::parse(name) {
            return Ok(Self::Prompt(command));
        }
        if let Some(command) = DataCommand::parse(name) {
            return Ok(Self::Data(command));
        }
        if let Some(command) = HelpCommand::parse(name) {
            return Ok(Self::Help(command));
        }
        if let Some(command) = PreviewCommand::parse(name) {
            return Ok(Self::Preview(command));
        }
        if let Some(direction) = DiagnosticDirection::from_command(name) {
            return Ok(Self::Diagnostic(direction));
        }
        if let Some(motion) = HunkMotion::parse(name) {
            return Ok(Self::Hunk(motion));
        }
        if let Some(command) = EditorCommand::parse(name) {
            return Ok(Self::Editor(command));
        }
        if let Some((digit, _, _)) = COUNT_COMMANDS.iter().find(|(_, id, _)| *id == name) {
            return Ok(Self::Count(*digit));
        }
        bail!("unknown native action {name}")
    }
}

pub(super) fn native_scope(id: &str) -> CommandScope {
    let action =
        NativeAction::resolve(id).expect("registered native actions should have a handler");
    let scopes = match action {
        NativeAction::Editor(
            EditorCommand::AttachSession
            | EditorCommand::CreateSession
            | EditorCommand::StopSession
            | EditorCommand::RestartSession,
        ) => &["session-manager"][..],
        NativeAction::Editor(EditorCommand::CloseWorkspaceSearch) => &["workspace-search"],
        NativeAction::Editor(
            EditorCommand::SetLanguage
            | EditorCommand::Reload
            | EditorCommand::KeepLocal
            | EditorCommand::UseWorkspace
            | EditorCommand::GotoFile,
        )
        | NativeAction::Text(_)
        | NativeAction::Diagnostic(_) => &["text"],
        NativeAction::Editor(EditorCommand::GotoDefinition) => {
            &[zess_protocol::DEFINITION_KEY_SCOPE]
        }
        NativeAction::Editor(EditorCommand::Write | EditorCommand::WriteQuit) => {
            return CommandScope::Focused {
                scopes: vec!["text".into(), "data".into()],
                surface: Some(CommandSurface::Workspace),
            };
        }
        NativeAction::Editor(
            EditorCommand::Quit
            | EditorCommand::Help
            | EditorCommand::CommandPrompt
            | EditorCommand::KeySequenceCancel,
        )
        | NativeAction::Prompt(_) => &["global"],
        NativeAction::Editor(_) => return CommandScope::Workspace,
        NativeAction::Help(_) => &["help"],
        NativeAction::Data(DataCommand::MoveDown | DataCommand::MoveUp) => &["data", "files.find"],
        NativeAction::Data(_) | NativeAction::Count(_) => &["data"],
        NativeAction::Preview(PreviewCommand::Focus) => &["text", "data"],
        NativeAction::Preview(PreviewCommand::Return) => {
            &["preview", "git-diff-editor", "git-history-preview"]
        }
        NativeAction::Preview(PreviewCommand::OpenSource) => {
            &["preview-source", "diff", "git-diff-editor"]
        }
        NativeAction::Preview(PreviewCommand::DiffApplySelection) => {
            &["diff", "diff-text", "git-diff-editor", "git-gutter"]
        }
        NativeAction::Preview(
            PreviewCommand::DiffSearchForward
            | PreviewCommand::DiffSearchBackward
            | PreviewCommand::DiffSearchNext
            | PreviewCommand::DiffSearchPrevious
            | PreviewCommand::DiffMoveNext
            | PreviewCommand::DiffMovePrevious
            | PreviewCommand::DiffGotoFirst
            | PreviewCommand::DiffGotoLast
            | PreviewCommand::DiffPageHalfDown
            | PreviewCommand::DiffPageHalfUp
            | PreviewCommand::DiffToggleSelection
            | PreviewCommand::DiffRangeSelection
            | PreviewCommand::DiffCancelRangeSelection
            | PreviewCommand::DiffSelectHunk
            | PreviewCommand::DiffEditSource
            | PreviewCommand::DiffToggleText,
        ) => &["diff", "diff-text", "git-diff-editor"],
        NativeAction::Preview(_) => &["preview", "data", "text"],
        NativeAction::Hunk(_) => &[
            "git-gutter",
            "diff",
            "diff-text",
            "git-diff-editor",
            "git-sidebar",
        ],
    };
    CommandScope::focused(scopes)
}

pub(super) const ALIASES: &[(&str, &str)] = &[
    ("e", "open"),
    ("edit", "open"),
    ("o", "open"),
    ("w", "write"),
    ("q", "quit"),
    ("q!", "quit!"),
    ("wq", "write-quit"),
    ("x", "write-quit"),
    ("xit", "write-quit"),
    ("n", "new"),
    ("vs", "vsplit"),
    ("sp", "hsplit"),
    ("hs", "hsplit"),
    ("split", "hsplit"),
    ("b", "buffer"),
    ("bn", "buffer-next"),
    ("bnext", "buffer-next"),
    ("bp", "buffer-previous"),
    ("bprev", "buffer-previous"),
    ("rl", "reload"),
    ("lang", "set-language"),
    ("session-manager", "session.manager.open"),
    ("session-manager.attach", "session.manager.attach"),
    ("session-manager.create", "session.manager.create"),
    ("session-manager.stop", "session.manager.stop"),
    ("session-manager.restart", "session.manager.restart"),
    ("workspace-search", "workspace.search.open"),
    ("workspace-search.close", "workspace.search.close"),
];

impl Session {
    pub(super) fn native_command(
        &mut self,
        origin: ViewId,
        action: NativeAction,
        argument: Value,
    ) -> Result<()> {
        let command = match action {
            NativeAction::Text(command) => {
                if origin != self.client_state.focus
                    && matches!(
                        command,
                        TextCommand::GotoWord
                            | TextCommand::SelectRegex
                            | TextCommand::SplitRegex
                            | TextCommand::SearchForward
                            | TextCommand::SearchBackward
                            | TextCommand::FindForward
                            | TextCommand::FindBackward
                            | TextCommand::TillForward
                            | TextCommand::TillBackward
                            | TextCommand::ReplaceCharacter
                            | TextCommand::SelectRegister
                            | TextCommand::TextObjectInside
                            | TextCommand::TextObjectAround
                            | TextCommand::SurroundAdd
                            | TextCommand::SurroundReplace
                            | TextCommand::SurroundDelete
                    )
                {
                    bail!("text input requires the focused view");
                }
                let buffer = self.client_state.views[&origin].location.buffer;
                let effect = self
                    .buffers
                    .get_mut(&buffer)
                    .and_then(Buffer::text)
                    .context("command requires a text buffer")?
                    .execute(origin, command)?;
                return self.text_effect_for(origin, effect);
            }
            NativeAction::Prompt(command) => {
                anyhow::ensure!(
                    origin == self.client_state.focus,
                    "prompt commands require the focused view"
                );
                return self.prompt_command(command, &argument);
            }
            NativeAction::Data(command) => return self.data_command(origin, command),
            NativeAction::Help(command) => {
                anyhow::ensure!(
                    origin == self.client_state.focus,
                    "help interaction requires the focused view"
                );
                return self.help_command(command);
            }
            NativeAction::Diagnostic(direction) => {
                self.goto_diagnostic(origin, direction);
                return Ok(());
            }
            NativeAction::Hunk(motion) => {
                let view = self.client_state.views.get_mut(&origin).unwrap();
                let count = std::mem::take(&mut view.count).value().unwrap_or(1);
                if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
                    view.location.diff_selection.move_hunk(
                        diff.index(view.location.diff_presentation),
                        motion,
                        count,
                    );
                    view.location.scroll_mode = ScrollMode::FollowSelection;
                }
                return Ok(());
            }
            NativeAction::Preview(command) => {
                if origin != self.client_state.focus
                    && matches!(
                        command,
                        PreviewCommand::DiffSearchForward | PreviewCommand::DiffSearchBackward
                    )
                {
                    bail!("preview interaction requires the focused view");
                }
                return match command {
                    PreviewCommand::DiffSearchForward => self.begin_diff_search(true),
                    PreviewCommand::DiffSearchBackward => self.begin_diff_search(false),
                    PreviewCommand::DiffSearchNext => self.search_diff(origin, true),
                    PreviewCommand::DiffSearchPrevious => self.search_diff(origin, false),
                    PreviewCommand::DiffMoveNext => self.move_diff(origin, true, false),
                    PreviewCommand::DiffMovePrevious => self.move_diff(origin, false, false),
                    PreviewCommand::DiffGotoFirst
                    | PreviewCommand::DiffGotoLast
                    | PreviewCommand::DiffPageHalfDown
                    | PreviewCommand::DiffPageHalfUp => self.navigate_diff(origin, command),
                    PreviewCommand::DiffToggleSelection => self.toggle_diff_selection(origin),
                    PreviewCommand::DiffRangeSelection => self.range_diff_selection(origin),
                    PreviewCommand::DiffCancelRangeSelection => {
                        self.cancel_diff_range_selection(origin);
                        Ok(())
                    }
                    PreviewCommand::DiffSelectHunk => self.select_diff_hunk(origin),
                    PreviewCommand::DiffApplySelection => self.apply_diff_selection(origin),
                    PreviewCommand::DiffEditSource => self.edit_diff_source(origin),
                    PreviewCommand::DiffToggleText => {
                        bail!("switching diff presentation requires a terminal preview")
                    }
                    PreviewCommand::OpenSource => self.open_preview_source(origin),
                    PreviewCommand::MoveLeft => self.move_preview(origin, ViewDirection::Left),
                    PreviewCommand::MoveRight => self.move_preview(origin, ViewDirection::Right),
                    PreviewCommand::MoveUp => self.move_preview(origin, ViewDirection::Up),
                    PreviewCommand::MoveDown => self.move_preview(origin, ViewDirection::Down),
                    PreviewCommand::Focus => self.focus_preview(origin),
                    PreviewCommand::Return => self.return_from_preview(origin),
                };
            }
            NativeAction::Count(digit) => {
                let view = self.client_state.views.get_mut(&origin).unwrap();
                if !matches!(
                    self.buffers[&view.location.buffer],
                    Buffer::Data { .. } | Buffer::Items { .. }
                ) {
                    bail!("command requires an item buffer");
                }
                view.count.push(digit);
                return Ok(());
            }
            NativeAction::Editor(command) => command,
        };
        if command == EditorCommand::BrowserOpenSource {
            return self.open_browser_source(origin, argument);
        }
        if origin != self.client_state.focus
            && matches!(
                command,
                EditorCommand::CommandPrompt
                    | EditorCommand::WorkspaceSearch
                    | EditorCommand::Help
                    | EditorCommand::KeySequenceCancel
                    | EditorCommand::FocusLeft
                    | EditorCommand::FocusDown
                    | EditorCommand::FocusUp
                    | EditorCommand::FocusRight
                    | EditorCommand::FocusNext
            )
        {
            bail!("editor interaction requires the focused view");
        }
        let argument = argument
            .get("argument")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match command {
            EditorCommand::SessionManager
            | EditorCommand::AttachSession
            | EditorCommand::CreateSession
            | EditorCommand::StopSession
            | EditorCommand::RestartSession => bail!("Session Manager requires a terminal client"),
            EditorCommand::KeepLocal | EditorCommand::UseWorkspace => {
                bail!("conflict resolution requires a conflicting document in the client");
            }
            EditorCommand::CommandPrompt | EditorCommand::WorkspaceSearch => {
                self.client_state.prompt = Some(Prompt {
                    kind: if command == EditorCommand::WorkspaceSearch {
                        PromptKind::WorkspaceSearch
                    } else {
                        PromptKind::Command
                    },
                    text: String::new(),
                    target: super::PromptTarget {
                        view: self.client_state.focus,
                        buffer: self.client_state.views[&self.client_state.focus]
                            .location
                            .buffer,
                    },
                    completion: None,
                    error: None,
                    cursor: 0,
                })
            }
            EditorCommand::CloseWorkspaceSearch => self.close_workspace_search(origin)?,
            EditorCommand::Help => self.show_help(),
            EditorCommand::KeySequenceCancel => {
                self.client_state.key_sequence.clear();
                self.client_state
                    .views
                    .get_mut(&self.client_state.focus)
                    .unwrap()
                    .count
                    .clear();
            }
            EditorCommand::FocusLeft => self.focus_direction(ViewDirection::Left)?,
            EditorCommand::FocusDown => self.focus_direction(ViewDirection::Down)?,
            EditorCommand::FocusUp => self.focus_direction(ViewDirection::Up)?,
            EditorCommand::FocusRight => self.focus_direction(ViewDirection::Right)?,
            EditorCommand::FocusNext => self.focus_next(1)?,
            EditorCommand::Exit => {
                self.request_stop(false)?;
            }
            EditorCommand::Quit => self.close_view_from(origin, false)?,
            EditorCommand::QuitForce => self.close_view_from(origin, true)?,
            EditorCommand::Write => {
                let buffer = self.client_state.views[&origin].location.buffer;
                let file_layer = matches!(
                    self.client_state.views.layer_content(origin),
                    Some(LayerContent::File)
                );
                match self.buffers.get_mut(&buffer).unwrap() {
                    Buffer::Text(_)
                        if self.client_state.views.parent(origin).is_some() && !file_layer =>
                    {
                        self.close_view_from(origin, false)?
                    }
                    Buffer::Text(_) => {
                        let text = self
                            .write_document(buffer, (!argument.is_empty()).then_some(argument))?;
                        let version = text.document_version();
                        let message = format!("{} written", text.path().unwrap().display());
                        self.client_state.operation_outcome =
                            Some(zess_protocol::CommandOutcome::Saved {
                                buffer_id: buffer,
                                version,
                            });
                        self.services.borrow_mut().invalidate_fs();
                        self.client_state.message = message;
                    }
                    Buffer::Data { .. } => self.dispatch(origin, "save", Value::Null)?,
                    _ => bail!("buffer is read only"),
                }
                self.language_server_saved(buffer);
                if let Err(error) = self.rebind_file_watch(buffer) {
                    self.client_state.message = format!("buffer saved; file watch: {error:#}");
                }
            }
            EditorCommand::WriteQuit => {
                let original_buffer = self.client_state.views[&origin].location.buffer;
                self.native_command(
                    origin,
                    NativeAction::Editor(EditorCommand::Write),
                    json!({"argument": argument}),
                )?;
                if self
                    .client_state
                    .views
                    .get(&origin)
                    .is_some_and(|view| view.location.buffer == original_buffer)
                {
                    self.close_view_from(origin, false)?;
                }
            }
            EditorCommand::Open => {
                self.ensure_buffer_switch_allowed(origin)?;
                let buffer = self.load_file(Path::new(argument))?;
                self.switch_buffer_with(origin, buffer, Value::Null)?;
            }
            EditorCommand::New => {
                self.ensure_buffer_switch_allowed(origin)?;
                let buffer = self.add_scratch_buffer();
                self.switch_buffer_with(origin, buffer, Value::Null)?;
            }
            EditorCommand::Vsplit => self.split(origin, Axis::Vertical)?,
            EditorCommand::Hsplit => self.split(origin, Axis::Horizontal)?,
            EditorCommand::BufferNext | EditorCommand::BufferPrevious => {
                self.ensure_buffer_switch_allowed(origin)?;
                let owner = self.preview_source(origin).unwrap_or(origin);
                self.close_plugin_navigation(self.client_state.views.page_id(owner), false)?;
                let ids = self
                    .buffers
                    .keys()
                    .copied()
                    .filter(|id| self.is_switchable_buffer(*id))
                    .collect::<Vec<_>>();
                let buffer = self.client_state.views[&owner].location.buffer;
                let next = if command == EditorCommand::BufferPrevious {
                    ids.iter().rev().find(|&&id| id < buffer).or(ids.last())
                } else {
                    ids.iter().find(|&&id| id > buffer).or(ids.first())
                }
                .copied()
                .context("no selectable editor buffers")?;
                self.switch_buffer_with(owner, next, Value::Null)?;
            }
            EditorCommand::Buffer => {
                let id = argument.parse()?;
                if !self.is_switchable_buffer(id) {
                    bail!("buffer {id} is not a selectable editor buffer");
                }
                self.switch_buffer_with(origin, id, Value::Null)?;
            }
            EditorCommand::Buffers => {
                self.client_state.message = self
                    .buffers
                    .keys()
                    .filter(|id| self.is_switchable_buffer(**id))
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            EditorCommand::SetLanguage => {
                let buffer = self.client_state.views[&origin].location.buffer;
                self.set_document_language(buffer, argument)?;
            }
            EditorCommand::Theme => {
                if argument.is_empty() {
                    let names = Theme::ALL.iter().map(Theme::name).collect::<Vec<_>>();
                    self.client_state.message = format!(
                        "Theme: {} (available: {})",
                        self.theme.name(),
                        names.join(", ")
                    );
                } else {
                    self.theme = Theme::named(argument).with_context(|| {
                        format!("Unknown theme {argument:?}. Run :theme to list themes.")
                    })?;
                    self.client_state.message = format!("Theme: {}", self.theme.name());
                }
            }
            EditorCommand::GotoFile => {
                self.ensure_buffer_switch_allowed(origin)?;
                let source = self.client_state.views[&origin].location.buffer;
                let text = self
                    .document(source)
                    .context("file navigation requires a text buffer")?;
                let references = text.file_references(origin);
                let source_path = text.path().map(Path::to_owned);
                self.buffers
                    .get_mut(&source)
                    .and_then(Buffer::text)
                    .expect("the navigation source is a text buffer")
                    .cancel_pending_command(origin);
                let (buffer_id, position, _) =
                    self.open_file_references(source_path.as_deref(), &references)?;
                if buffer_id != source {
                    self.switch_buffer_with(origin, buffer_id, Value::Null)?;
                }
                if let Some(position) = position {
                    self.buffers
                        .get_mut(&buffer_id)
                        .and_then(Buffer::text)
                        .expect("opening a workspace file provides a text buffer")
                        .select_at(origin, position, false);
                }
            }
            EditorCommand::GotoDefinition => self.goto_definition(origin)?,
            EditorCommand::Reload => {
                let buffer = self.client_state.views[&origin].location.buffer;
                let Some(Buffer::Text(text)) = self.buffers.get_mut(&buffer) else {
                    bail!("command requires a file buffer");
                };
                text.reload(origin)?;
                self.rebind_file_watch(buffer)?;
                self.services.borrow_mut().invalidate_fs();
                self.client_state.message = "File reloaded".into();
                self.refresh_context_plugins()?;
            }
            EditorCommand::ConfigReload => {
                self.client_state.message.clear();
                if self.plugin_buffers().any(|(kind, modified)| {
                    modified
                        && !self
                            .scripts
                            .as_ref()
                            .is_some_and(|runtime| runtime.is_native_buffer(kind))
                }) {
                    bail!("save or undo pending buffer changes before reloading");
                }
                self.reload()?;
                let resource_refresh = self.reload_resource_pages();
                self.reconfigure_client_views()?;
                self.emit_event("reload", json!({"generation":self.generation}))
                    .context("reload hook failed after installing the configuration")?;
                resource_refresh?;
                if self.client_state.message.is_empty() {
                    self.client_state.message = "user plugins reloaded".into();
                }
                if self.client_state.current_operation.is_some() {
                    let message = std::mem::take(&mut self.client_state.message);
                    self.client_state
                        .operation_outcome
                        .get_or_insert(zess_protocol::CommandOutcome::Message { message });
                }
            }
            EditorCommand::BrowserOpenSource => {
                unreachable!("handled before parsing command arguments")
            }
        }
        Ok(())
    }

    pub(super) fn resolve_command(
        &mut self,
        name: &str,
        argument: &Value,
    ) -> Result<CommandOutput> {
        self.scripts
            .as_mut()
            .context("plugin runtime unavailable")?
            .command(name, argument)
    }

    pub(super) fn execute_view_command(
        &mut self,
        owner: ViewId,
        command: Result<CommandOutput>,
    ) -> Result<()> {
        self.client_state.views.get_mut(&owner).unwrap().jump = None;
        let result = (|| -> Result<bool> {
            Ok(match command? {
                CommandOutput::Native { name, argument }
                | CommandOutput::Request(HostRequest::Action { name, argument }) => {
                    let action = NativeAction::resolve(&name)?;
                    if !matches!(
                        action,
                        NativeAction::Text(_)
                            | NativeAction::Prompt(_)
                            | NativeAction::Editor(EditorCommand::Help)
                    ) {
                        self.cancel_text_command(owner);
                    }
                    self.native_command(owner, action, argument)?;
                    matches!(
                        action,
                        NativeAction::Count(_) | NativeAction::Data(DataCommand::SelectRegister)
                    )
                }
                CommandOutput::Request(request) => {
                    self.cancel_text_command(owner);
                    self.request(owner, request)?;
                    false
                }
                CommandOutput::Value(value) => {
                    self.cancel_text_command(owner);
                    if !value.is_null() {
                        self.client_state.message = value.to_string();
                    }
                    false
                }
            })
        })();
        if !matches!(result, Ok(true))
            && let Some(view) = self.client_state.views.get_mut(&owner)
        {
            view.count.clear();
            view.register = RegisterInput::None;
        }
        result.map(|_| ())
    }

    pub(super) fn execute_command(&mut self, name: &str, argument: Value) -> Result<()> {
        let origin = self.client_state.focus;
        let command = (|| {
            {
                let scripts = self
                    .scripts
                    .as_ref()
                    .context("plugin runtime unavailable")?;
                let (scopes, _) = self.view_key_context(origin);
                scripts.with_commands(|catalog| {
                    let command = catalog
                        .resolve(name)
                        .with_context(|| format!("unknown command: {name}"))?;
                    command.require_available(
                        CommandContext {
                            scopes: &scopes,
                            buffer_kind: self.command_buffer_kind(origin),
                            ..Default::default()
                        },
                        name,
                    )
                })?
            }
            self.resolve_command(name, &argument)
        })();
        self.execute_view_command(origin, command)
    }
}
