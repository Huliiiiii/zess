use super::*;
pub(super) use zess_plugin::DataCommand;
use zess_plugin::{
    CommandScope, CommandSurface, DiffSelectionCommand, HunkMotion, PaneCommand,
    ProjectEditsCommand, RestartTarget, StackCommand,
};
use zess_protocol::{
    CODE_ACTION_COMMAND, FORMAT_COMMAND, GOTO_DEFINITION_COMMAND, GOTO_REFERENCES_COMMAND,
    TOGGLE_INLAY_HINTS_COMMAND,
};
use zess_text::{DiagnosticDirection, SourceCopyCommand};

macro_rules! native_commands {
    ($kind:ident, $table:ident, { $( $variant:ident => ($id:tt, $description:literal) ),+ $(,)? }) => {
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
    Quit => ("quit", "Close view or quit"),
    QuitForce => ("quit!", "Close the view without saving"),
    Exit => ("exit", "Stop the server"),
    New => ("new", "Open a scratch buffer"),
    Vsplit => ("vsplit", "Split vertically"),
    Hsplit => ("hsplit", "Split horizontally"),
    Buffer => ("buffer", "Switch to a buffer"),
    Buffers => ("buffers", "List buffer IDs"),
    BufferNext => ("buffer-next", "Go to next buffer"),
    BufferPrevious => ("buffer-previous", "Go to previous buffer"),
    Reload => ("reload", "Discard changes and reload the current file"),
    KeepLocal => ("document.keep-local", "Resolve the conflict using the local document"),
    UseWorkspace => ("document.use-workspace", "Resolve the conflict using the workspace document"),
    SetLanguage => ("set-language", "Set or show the current buffer language"),
    Theme => ("theme", "Set or list session themes"),
    Git => ("git", "Run a Git subcommand"),
    GotoFile => ("goto-file", "Open files referenced by the selection or cursor"),
    GotoDefinition => (GOTO_DEFINITION_COMMAND, "Go to definition"),
    GotoReferences => (GOTO_REFERENCES_COMMAND, "Find references including the declaration"),
    CodeAction => (CODE_ACTION_COMMAND, "Show code actions for the selection"),
    Format => (FORMAT_COMMAND, "Format the current file"),
    ToggleInlayHints => (TOGGLE_INLAY_HINTS_COMMAND, "Toggle inlay hints"),
    ConfigReload => ("config-reload", "Restart plugin scripts"),
    CommandPrompt => ("command-prompt", "Enter a command"),
    CopySessionId => ("copy-session-id", "Copy the current session ID to the clipboard"),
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
    DiffSearchNext => ("diff.search-next", "Go to next diff search match"),
    DiffSearchPrevious => ("diff.search-previous", "Go to previous diff search match"),
    DiffApplySelection => ("diff.apply-selection", "Stage or unstage lines"),
    DiffEditSource => ("diff.edit-source", "Edit source at this line"),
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
    CompleteNext => ("prompt.complete-next", "Select next command completion"),
    CompletePrevious => ("prompt.complete-previous", "Select previous command completion"),
    CompleteLeft => ("prompt.complete-left", "Select previous command completion"),
    CompleteRight => ("prompt.complete-right", "Select next command completion"),
    CompleteUp => ("prompt.complete-up", "Select previous completion row"),
    CompleteDown => ("prompt.complete-down", "Select next completion row"),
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

pub(super) fn register_commands(runtime: &mut zess_script::ScriptRuntime) {
    for (id, description) in command_infos() {
        runtime.register_native_action(id, description, native_scope(id));
    }
    for (id, description) in command_line_infos() {
        runtime.register_native_command(id, description, native_scope(id));
    }
    for command in SourceCopyCommand::ALL {
        let id = command.command();
        let description = command.description();
        let scope = native_scope(id);
        if matches!(command, SourceCopyCommand::Word) {
            zess_plugin::PluginRegistrar::command(
                runtime,
                id,
                description,
                scope,
                HostRequest::Action {
                    name: SourceCopyCommand::SymbolName.command().into(),
                    argument: json!({"argument": SourceCopyCommand::WORD_ARGUMENT}),
                },
            );
        } else {
            runtime.register_native_command(id, description, scope);
        }
    }
}

fn command_line_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
    EDITOR_COMMANDS
        .iter()
        .copied()
        .chain(StackCommand::action_infos())
        .chain(PaneCommand::action_infos())
        .chain(ProjectEditsCommand::action_infos())
        .chain(RestartTarget::action_infos())
        .filter(|(id, _)| {
            !matches!(
                *id,
                "command-prompt" | "key-sequence-cancel" | "workspace.search.close"
            )
        })
        .chain(DataCommand::action_infos().filter(|(id, _)| {
            matches!(
                DataCommand::parse(id),
                Some(DataCommand::Filter | DataCommand::SelectAll)
            )
        }))
        .chain(
            TEXT_COMMANDS
                .iter()
                .copied()
                .filter(|(id, _)| TextCommand::parse(id).is_some_and(stack_edit_command)),
        )
        .chain(HunkMotion::ALL.map(|motion| (motion.id(), motion.description())))
        .chain(
            DiagnosticDirection::ALL
                .map(|direction| (direction.command(), direction.description())),
        )
}

fn command_infos() -> impl Iterator<Item = (&'static str, &'static str)> {
    EDITOR_COMMANDS
        .iter()
        .copied()
        .chain(StackCommand::action_infos())
        .chain(PaneCommand::action_infos())
        .chain(ProjectEditsCommand::action_infos())
        .chain(RestartTarget::action_infos())
        .chain(DataCommand::action_infos())
        .chain(
            HELP_COMMANDS
                .iter()
                .chain(PREVIEW_COMMANDS)
                .chain(PROMPT_COMMANDS)
                .chain(TEXT_COMMANDS)
                .copied(),
        )
        .chain(DiffSelectionCommand::action_infos())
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
    Stack,
    Pane,
    Excerpts(&'static str),
    Restart,
    Prompt(PromptCommand),
    Data(DataCommand),
    Help(HelpCommand),
    Preview(PreviewCommand),
    DiffSelection(DiffSelectionCommand),
    Diagnostic(DiagnosticDirection),
    SourceCopy(SourceCopyCommand),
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
        if let Some((_, scope)) = ProjectEditsCommand::parse(name) {
            return Ok(Self::Excerpts(scope));
        }
        if RestartTarget::parse(name).is_some() {
            return Ok(Self::Restart);
        }
        if PaneCommand::parse(name).is_some() {
            return Ok(Self::Pane);
        }
        if StackCommand::action_infos().any(|(id, _)| id == name) {
            return Ok(Self::Stack);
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
        if let Some(command) = SourceCopyCommand::from_command(name) {
            return Ok(Self::SourceCopy(command));
        }
        if let Some(command) = DiffSelectionCommand::parse(name) {
            return Ok(Self::DiffSelection(command));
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

const fn stack_edit_command(command: TextCommand) -> bool {
    matches!(
        command,
        TextCommand::Yank
            | TextCommand::PasteBefore
            | TextCommand::PasteAfter
            | TextCommand::Delete
            | TextCommand::DeleteWithoutYank
            | TextCommand::Undo
            | TextCommand::Redo
    )
}

fn native_scope(id: &str) -> CommandScope {
    let action =
        NativeAction::resolve(id).expect("registered native actions should have a handler");
    let scopes = match action {
        NativeAction::Editor(
            EditorCommand::AttachSession
            | EditorCommand::CreateSession
            | EditorCommand::StopSession
            | EditorCommand::RestartSession,
        ) => &["session-manager"][..],
        NativeAction::Stack
            if matches!(
                id,
                "stack.save-and-remove" | "stack.force-remove" | "stack.move-to" | "data.select"
            ) =>
        {
            &["stack-manager"]
        }
        NativeAction::Text(command) if stack_edit_command(command) => &["text", "stack-manager"],
        NativeAction::Excerpts(scope) => return CommandScope::focused(&[scope]),
        NativeAction::Editor(EditorCommand::CloseWorkspaceSearch) => &["workspace-search"],
        NativeAction::Editor(
            EditorCommand::SetLanguage
            | EditorCommand::Reload
            | EditorCommand::KeepLocal
            | EditorCommand::UseWorkspace
            | EditorCommand::GotoFile,
        )
        | NativeAction::Text(_)
        | NativeAction::SourceCopy(_)
        | NativeAction::Diagnostic(_) => &["text"],
        NativeAction::Editor(EditorCommand::GotoDefinition) => {
            &[zess_protocol::DEFINITION_KEY_SCOPE]
        }
        NativeAction::Editor(EditorCommand::GotoReferences) => {
            &[zess_protocol::REFERENCES_KEY_SCOPE]
        }
        NativeAction::Editor(EditorCommand::CodeAction) => &[zess_protocol::CODE_ACTION_KEY_SCOPE],
        NativeAction::Editor(EditorCommand::Format) => &[zess_protocol::FORMAT_KEY_SCOPE],
        NativeAction::Editor(EditorCommand::ToggleInlayHints) => {
            &[zess_protocol::INLAY_HINTS_KEY_SCOPE]
        }
        NativeAction::Editor(EditorCommand::Write | EditorCommand::WriteQuit) => {
            return CommandScope::Focused {
                scopes: vec!["text".into(), "data".into()],
                surface: Some(CommandSurface::Workspace),
            };
        }
        NativeAction::Prompt(PromptCommand::Submit | PromptCommand::Cancel) => {
            &["global", zess_plugin::CONFIRMATION_KEY_SCOPE]
        }
        NativeAction::Editor(
            EditorCommand::Quit
            | EditorCommand::Help
            | EditorCommand::CommandPrompt
            | EditorCommand::KeySequenceCancel,
        )
        | NativeAction::Prompt(_) => &["global"],
        NativeAction::Stack
        | NativeAction::Pane
        | NativeAction::Restart
        | NativeAction::Editor(_) => {
            return CommandScope::Workspace;
        }
        NativeAction::Help(_) => &["help"],
        NativeAction::Data(DataCommand::Refresh) => &["data", "workspace-search"],
        NativeAction::Data(DataCommand::Filter) => &[zess_protocol::FILTER_LIST_KEY_SCOPE],
        NativeAction::Data(DataCommand::MoveDown | DataCommand::MoveUp) => &["data", "files.find"],
        NativeAction::Data(DataCommand::Tree(_)) => zess_plugins::builtin::FILE_TREE_SCOPES,
        NativeAction::Data(_) | NativeAction::Count(_) => &["data"],
        NativeAction::Preview(PreviewCommand::Focus) => &["text", "data"],
        NativeAction::Preview(PreviewCommand::Return) => {
            &["preview", "git-diff-editor", "git-history-preview"]
        }
        NativeAction::Preview(PreviewCommand::OpenSource) => {
            &["preview-source", "diff", "git-diff-editor"]
        }
        NativeAction::Preview(PreviewCommand::DiffApplySelection) => {
            &["git-selection-unstaged", "git-selection-staged"]
        }
        NativeAction::Preview(
            PreviewCommand::DiffSearchForward
            | PreviewCommand::DiffSearchBackward
            | PreviewCommand::DiffSearchNext
            | PreviewCommand::DiffSearchPrevious
            | PreviewCommand::DiffEditSource,
        ) => &["diff", "diff-text", "git-diff-editor"],
        NativeAction::Preview(_) => &["preview", "data", "text"],
        NativeAction::DiffSelection(DiffSelectionCommand::MoveHunk(_)) => &[
            "git-gutter",
            "diff",
            "diff-text",
            "git-diff-editor",
            "git-sidebar",
        ],
        NativeAction::DiffSelection(_) => &["diff", "diff-text", "git-diff-editor"],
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
    ("fmt", FORMAT_COMMAND),
];

impl Session {
    pub(super) fn native_command(
        &mut self,
        origin: ViewId,
        action: NativeAction,
        argument: &Value,
    ) -> Result<()> {
        match action {
            NativeAction::Excerpts(_) => {
                bail!("excerpt navigation requires a terminal client")
            }
            NativeAction::Restart => bail!("restart commands require a terminal client"),
            NativeAction::Pane => bail!("pane commands require a terminal client"),
            NativeAction::Stack => bail!("stack commands require a terminal client"),
            NativeAction::Text(command) => self.text_command(origin, command),
            NativeAction::Prompt(command) => {
                anyhow::ensure!(
                    origin == self.client_state.focus,
                    "prompt commands require the focused view"
                );
                self.prompt_command(command, argument)
            }
            NativeAction::Data(command) => self.data_command(origin, command),
            NativeAction::Help(command) => {
                anyhow::ensure!(
                    origin == self.client_state.focus,
                    "help interaction requires the focused view"
                );
                self.help_command(command)
            }
            NativeAction::Diagnostic(direction) => {
                self.goto_diagnostic(origin, direction);
                Ok(())
            }
            NativeAction::SourceCopy(command) => {
                let command = command.with_argument(argument["argument"].as_str());
                let buffer = self.client_state.views[&origin].location.buffer;
                let text = self
                    .buffers
                    .get_mut(&buffer)
                    .and_then(Buffer::text)
                    .context("Copying source information requires a text buffer")?;
                let relative_path = text
                    .path()
                    .and_then(|path| path.strip_prefix(&self.workspace).ok())
                    .and_then(Path::to_str)
                    .map(str::to_owned);
                let mut effect = text.copy_source(origin, command, relative_path.as_deref())?;
                if matches!(command, SourceCopyCommand::SymbolName)
                    && let Some(word) = effect.clipboard.take()
                {
                    let (row, column) = text.view(origin).cursor();
                    let position = zess_protocol::SymbolPosition {
                        buffer_id: buffer,
                        version: text.document_version(),
                        row,
                        column,
                    };
                    self.copy_symbol_name(position, word);
                }
                self.text_effect_for(origin, effect)
            }
            NativeAction::DiffSelection(command) => {
                self.diff_selection_command(origin, command);
                Ok(())
            }
            NativeAction::Preview(command) => self.preview_command(origin, command),
            NativeAction::Count(digit) => {
                let view = self.client_state.views.get_mut(&origin).unwrap();
                if !matches!(
                    self.buffers[&view.location.buffer],
                    Buffer::Data { .. } | Buffer::Items { .. }
                ) {
                    bail!("command requires an item buffer");
                }
                view.count.push(digit);
                Ok(())
            }
            NativeAction::Editor(command) => self.editor_command(origin, command, argument),
        }
    }

    fn text_command(&mut self, origin: ViewId, command: TextCommand) -> Result<()> {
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
        self.text_effect_for(origin, effect)
    }

    fn preview_command(&mut self, origin: ViewId, command: PreviewCommand) -> Result<()> {
        if origin != self.client_state.focus
            && matches!(
                command,
                PreviewCommand::DiffSearchForward | PreviewCommand::DiffSearchBackward
            )
        {
            bail!("preview interaction requires the focused view");
        }
        match command {
            PreviewCommand::DiffSearchForward => self.begin_diff_search(true)?,
            PreviewCommand::DiffSearchBackward => self.begin_diff_search(false)?,
            PreviewCommand::DiffSearchNext => self.search_diff(origin, true)?,
            PreviewCommand::DiffSearchPrevious => self.search_diff(origin, false)?,
            PreviewCommand::DiffApplySelection => self.apply_diff_selection(origin)?,
            PreviewCommand::DiffEditSource => self.edit_diff_source(origin)?,
            PreviewCommand::OpenSource => self.open_preview_source(origin)?,
            PreviewCommand::MoveLeft => self.move_preview(origin, ViewDirection::Left),
            PreviewCommand::MoveRight => self.move_preview(origin, ViewDirection::Right),
            PreviewCommand::MoveUp => self.move_preview(origin, ViewDirection::Up),
            PreviewCommand::MoveDown => self.move_preview(origin, ViewDirection::Down),
            PreviewCommand::Focus => self.focus_preview(origin)?,
            PreviewCommand::Return => self.return_from_preview(origin)?,
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The dispatch applies the origin and focus rules before interpreting the editor command and its argument in that context."
    )]
    fn editor_command(
        &mut self,
        origin: ViewId,
        command: EditorCommand,
        argument: &Value,
    ) -> Result<()> {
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
            EditorCommand::Git => self.start_git_command(argument)?,
            EditorCommand::CopySessionId => bail!("copy-session-id requires a terminal client"),
            EditorCommand::SessionManager
            | EditorCommand::AttachSession
            | EditorCommand::CreateSession
            | EditorCommand::StopSession
            | EditorCommand::RestartSession => bail!("Session Manager requires a terminal client"),
            EditorCommand::KeepLocal | EditorCommand::UseWorkspace => {
                bail!("conflict resolution requires a conflicting document in the client");
            }
            EditorCommand::CommandPrompt | EditorCommand::WorkspaceSearch => {
                self.open_prompt(Prompt {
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
                })?;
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
            EditorCommand::FocusNext => self.focus_next()?,
            EditorCommand::Exit => {
                self.request_stop(false)?;
            }
            EditorCommand::Quit => self.close_view_from(origin, false)?,
            EditorCommand::QuitForce => self.close_view_from(origin, true)?,
            EditorCommand::Write | EditorCommand::WriteQuit => {
                let buffer = self.client_state.views[&origin].location.buffer;
                let close = command == EditorCommand::WriteQuit;
                if !self.defer_file_save(buffer, resources::SaveTarget::View { origin, close })? {
                    self.write_view(origin, argument, close)?;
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
                self.cycle_editor_buffers(origin, command == EditorCommand::BufferPrevious)?;
            }
            EditorCommand::Buffer => {
                let id = argument.parse()?;
                if !self.is_switchable_buffer(id) {
                    bail!("buffer {id} is not a selectable editor buffer");
                }
                self.switch_buffer_with(origin, id, Value::Null)?;
            }
            EditorCommand::Buffers => {
                self.client_state.status = self
                    .buffers
                    .keys()
                    .filter(|id| self.is_switchable_buffer(**id))
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
                    .into();
            }
            EditorCommand::SetLanguage => {
                let buffer = self.client_state.views[&origin].location.buffer;
                self.set_document_language(buffer, argument)?;
            }
            EditorCommand::Theme => {
                if argument.is_empty() {
                    let names = Theme::ALL.iter().map(Theme::name).collect::<Vec<_>>();
                    self.client_state.status = format!(
                        "Theme: {} (available: {})",
                        self.theme().name(),
                        names.join(", ")
                    )
                    .into();
                } else {
                    self.set_theme(argument)?;
                }
            }
            EditorCommand::GotoFile => self.goto_file(origin)?,
            EditorCommand::GotoDefinition => self.goto_definition(origin)?,
            EditorCommand::GotoReferences
            | EditorCommand::CodeAction
            | EditorCommand::Format
            | EditorCommand::ToggleInlayHints => {
                bail!("this language command requires a terminal client")
            }
            EditorCommand::Reload => {
                let buffer = self.client_state.views[&origin].location.buffer;
                let Some(Buffer::Text(text)) = self.buffers.get_mut(&buffer) else {
                    bail!("command requires a file buffer");
                };
                text.reload(origin)?;
                self.client_state.status = self.finish_document_reload(buffer);
            }
            EditorCommand::ConfigReload => self.reload_configuration()?,
        }
        Ok(())
    }

    pub(super) fn write_view(&mut self, origin: ViewId, argument: &str, close: bool) -> Result<()> {
        let buffer = self.client_state.views[&origin].location.buffer;
        let file_layer = matches!(
            self.client_state.views.layer_content(origin),
            Some(LayerContent::File)
        );
        match self.buffers.get_mut(&buffer).unwrap() {
            Buffer::Text(_) if self.client_state.views.parent(origin).is_some() && !file_layer => {
                self.close_view_from(origin, false)?;
            }
            Buffer::Text(_) => {
                let text =
                    self.write_document(buffer, (!argument.is_empty()).then_some(argument))?;
                let version = text.document_version();
                let message = format!("{} written", text.path().unwrap().display());
                self.client_state.operation_outcome = Some(zess_protocol::CommandOutcome::Saved {
                    buffer_id: buffer,
                    version,
                });
                self.services.borrow_mut().invalidate_fs();
                self.client_state.status = message.into();
            }
            Buffer::Data { .. } => self.dispatch(origin, "save", Value::Null)?,
            _ => bail!("buffer is read only"),
        }
        self.language_server_saved(buffer);
        if let Err(error) = self.rebind_file_watch(buffer) {
            self.client_state.status = "buffer saved".into();
            self.client_state
                .status
                .errors
                .push(zess_error::ErrorReport::capture(
                    &error.context("file watch"),
                ));
        }
        if close
            && self
                .client_state
                .views
                .get(&origin)
                .is_some_and(|view| view.location.buffer == buffer)
        {
            self.close_view_from(origin, false)?;
        }
        Ok(())
    }

    fn cycle_editor_buffers(&mut self, origin: ViewId, previous: bool) -> Result<()> {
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
        let next = if previous {
            ids.iter()
                .rev()
                .find(|&&id| id < buffer)
                .or_else(|| ids.last())
        } else {
            ids.iter().find(|&&id| id > buffer).or_else(|| ids.first())
        }
        .copied()
        .context("no selectable editor buffers")?;
        self.switch_buffer_with(owner, next, Value::Null)
    }

    fn goto_file(&mut self, origin: ViewId) -> Result<()> {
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
                .jump_to_position(origin, position);
        }
        Ok(())
    }

    fn reload_configuration(&mut self) -> Result<()> {
        self.client_state.status = SessionStatus::default();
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
        self.emit_event("reload", &json!({"generation":self.generation}))
            .context("reload hook failed after installing the configuration")?;
        resource_refresh?;
        if self.client_state.status.is_empty() {
            self.client_state.status = "user plugins reloaded".into();
        }
        if self.client_state.current_operation.is_some() {
            let status = std::mem::take(&mut self.client_state.status);
            self.client_state
                .operation_outcome
                .get_or_insert_with(|| zess_protocol::CommandOutcome::from_status(status));
        }
        Ok(())
    }

    pub(super) fn blocks_script_confirmation(&self, request: &HostRequest) -> bool {
        matches!(request, HostRequest::Action { name, .. }
            if self.prompts().any(Prompt::is_command_confirmation)
                && matches!(NativeAction::resolve(name), Ok(NativeAction::Prompt(PromptCommand::Submit))))
    }

    pub(super) fn resolve_command(
        &mut self,
        name: &str,
        argument: &Value,
        source: Option<(
            &zess_protocol::CommandTarget,
            Option<&zess_protocol::document::ScriptDocument>,
        )>,
    ) -> Result<CommandOutput> {
        let output = self.script_command(name, argument, source)?;
        if let CommandOutput::Request(request) = &output
            && self.blocks_script_confirmation(request)
        {
            return Ok(CommandOutput::Value(Value::Null));
        }
        Ok(output)
    }

    pub(super) fn set_theme(&mut self, name: &str) -> Result<()> {
        let theme = Theme::named(name)
            .with_context(|| format!("Unknown theme {name:?}. Run :theme to list themes."))?;
        self.client_state.status = format!("Theme: {}", theme.name()).into();
        self.theme_override = Some(theme);
        Ok(())
    }

    pub(super) fn with_view_command(
        &mut self,
        owner: ViewId,
        command: impl FnOnce(&mut Self) -> Result<bool>,
    ) -> Result<()> {
        self.client_state.views.get_mut(&owner).unwrap().jump = None;
        let result = command(self);
        if !matches!(result, Ok(true))
            && let Some(view) = self.client_state.views.get_mut(&owner)
        {
            view.count.clear();
            view.register = RegisterInput::None;
        }
        result.map(|_| ())
    }

    pub(super) fn execute_view_command(
        &mut self,
        owner: ViewId,
        command: Result<CommandOutput>,
    ) -> Result<()> {
        self.with_view_command(owner, |session| {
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
                        session.cancel_text_command(owner);
                    }
                    session.native_command(owner, action, &argument)?;
                    matches!(
                        action,
                        NativeAction::Count(_) | NativeAction::Data(DataCommand::SelectRegister)
                    )
                }
                CommandOutput::Request(request) => {
                    session.cancel_text_command(owner);
                    session.request(owner, request)?;
                    false
                }
                CommandOutput::Value(value) => {
                    session.cancel_text_command(owner);
                    if !value.is_null() {
                        session.client_state.status = value.to_string().into();
                    }
                    false
                }
            })
        })
    }

    pub(super) fn execute_command(&mut self, name: &str, argument: &Value) -> Result<()> {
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
                })?;
            }
            self.resolve_command(name, argument, None)
        })();
        self.execute_view_command(origin, command)
    }
}
