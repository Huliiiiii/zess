//! Helix-core backed editing primitives for Zess terminal views.
//!
//! Editing, grapheme movement, selection mapping, and branching history use
//! Helix's MPL-2.0 core at the revision pinned in Cargo.toml.
use std::{
    collections::{BTreeMap, HashMap},
    ops,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use helix_core::{
    Assoc, LineEnding, Operation, Rope, RopeSlice, SmallVec, Transaction,
    chars::char_is_word,
    doc_formatter::{DocumentFormatter, FormattedGrapheme, TextFormat},
    graphemes::{Grapheme, next_grapheme_boundary, prev_grapheme_boundary},
    history::{History, State},
    line_ending::auto_detect_line_ending,
    movement::{self, Direction, Movement},
    syntax::{Highlight, HighlightEvent, OverlayHighlighter, OverlayHighlights},
    text_annotations::TextAnnotations,
    textobject::TextObject,
};
use helix_stdx::rope::RopeSliceExt;
use unicode_width::UnicodeWidthStr;
use zess_platform::{FileSystem, NativeFileSystem};
use zess_plugin::{CommandCount, OutlineSymbol};
use zess_ui::{FrameRow, JUMP_LABEL_STYLE, SELECTION_STYLE, ScrollMode, Span};

mod commands;
mod diagnostics;
pub mod diff;
mod excerpt_motion;
mod excerpts;
pub use excerpt_motion::ExcerptMotion;
mod inlay;
use inlay::DisplayLayout;
mod jump;
mod source;
mod wrap;
pub use diagnostics::DiagnosticDirection;
pub use helix_core::{Range, Selection};
use jump::TextPosition;
pub use jump::TrackedJump;
pub use source::{SourceCopyCommand, SourceLine};
pub use wrap::wrap_indicator_width;
pub use zess_protocol::editor_events::Cursor;
use zess_protocol::restart::{DraftSource, RestartDraft};

mod document;
pub use document::{DocumentStep, ProjectRevision};
mod language;
pub mod runtime;

pub use language::{HelixSyntaxProvider, SyntaxProvider};
use language::{LanguageAttachment, VisibleHighlights};

#[cfg(test)]
mod tests;

macro_rules! text_commands {
    (
        $( $variant:ident => ($id:literal, $description:literal) ),+ ;
        $( $object:ident => ($capture:literal, $object_label:literal) ),+ $(,)?
    ) => {
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub enum SyntaxObject {
            $( $object, )+
        }

        impl SyntaxObject {
            const fn capture_name(self) -> &'static str {
                match self {
                    $( Self::$object => $capture, )+
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        pub enum TextCommand {
            $( $variant, )+
            GotoSyntaxObject(SyntaxObject, Direction),
        }

        impl TextCommand {
            pub fn parse(id: &str) -> Option<Self> {
                match id {
                    $( $id => Some(Self::$variant), )+
                    $(
                        concat!("goto-previous-", $capture) => Some(Self::GotoSyntaxObject(SyntaxObject::$object, Direction::Backward)),
                        concat!("goto-next-", $capture) => Some(Self::GotoSyntaxObject(SyntaxObject::$object, Direction::Forward)),
                    )+
                    _ => None,
                }
            }

            pub const fn id(self) -> &'static str {
                match self {
                    $( Self::$variant => $id, )+
                    $(
                        Self::GotoSyntaxObject(SyntaxObject::$object, Direction::Backward) => concat!("goto-previous-", $capture),
                        Self::GotoSyntaxObject(SyntaxObject::$object, Direction::Forward) => concat!("goto-next-", $capture),
                    )+
                }
            }
        }

        /// Named editing operations available to configurable keymaps and command callers.
        pub const TEXT_COMMANDS: &[(&str, &str)] = &[
            $( ($id, $description), )+
            $(
                (concat!("goto-previous-", $capture), concat!("Go to previous ", $object_label)),
                (concat!("goto-next-", $capture), concat!("Go to next ", $object_label)),
            )+
        ];
    };
}

text_commands! {
    AddNewlineAbove => ("add-newline-above", "Add newlines above selections"),
    AddNewlineBelow => ("add-newline-below", "Add newlines below selections"),
    Append => ("append", "Enter insert mode after selections"),
    AppendLineEnd => ("append-line-end", "Enter insert mode at line ends"),
    Change => ("change", "Yank and replace selections in insert mode"),
    ChangeWithoutYank => ("change-without-yank", "Replace selections in insert mode without yanking"),
    CollapseSelection => ("collapse-selection", "Collapse selections to their cursors"),
    CopySelectionDown => ("copy-selection-down", "Copy each selection to following matching lines"),
    Count0 => ("count-0", "Append 0 to the command count"),
    Count1 => ("count-1", "Append 1 to the command count"),
    Count2 => ("count-2", "Append 2 to the command count"),
    Count3 => ("count-3", "Append 3 to the command count"),
    Count4 => ("count-4", "Append 4 to the command count"),
    Count5 => ("count-5", "Append 5 to the command count"),
    Count6 => ("count-6", "Append 6 to the command count"),
    Count7 => ("count-7", "Append 7 to the command count"),
    Count8 => ("count-8", "Append 8 to the command count"),
    Count9 => ("count-9", "Append 9 to the command count"),
    Delete => ("delete", "Yank and delete selections"),
    DeleteWithoutYank => ("delete-without-yank", "Delete selections without yanking"),
    DeleteBackward => ("delete-backward", "Delete previous graphemes in insert mode"),
    DeleteForward => ("delete-forward", "Delete next graphemes in insert mode"),
    Escape => ("escape", "Enter normal mode and cancel pending input"),
    ExtendLines => ("extend-lines", "Select complete lines containing selections"),
    FindBackward => ("find-backward", "Select to the previous occurrence of a character"),
    FindForward => ("find-forward", "Select to the next occurrence of a character"),
    GotoFileEnd => ("goto-file-end", "Go to last line"),
    GotoFileStart => ("goto-file-start", "Go to first line"),
    GotoFirstNonwhitespace => ("goto-first-nonwhitespace", "Go to first nonwhitespace character"),
    GotoLineEnd => ("goto-line-end", "Go to line end"),
    GotoLineStart => ("goto-line-start", "Go to line start"),
    GotoNextParagraph => ("goto-next-paragraph", "Go to next paragraph"),
    GotoPreviousParagraph => ("goto-previous-paragraph", "Go to previous paragraph"),
    GotoWord => ("goto-word", "Jump to a two-character word label"),
    Insert => ("insert", "Enter insert mode before selections"),
    InsertLineStart => ("insert-line-start", "Enter insert mode at first nonwhitespace characters"),
    InsertNewline => ("insert-newline", "Insert newlines with indentation"),
    InsertTab => ("insert-tab", "Insert indentation"),
    Indent => ("indent", "Indent selected lines"),
    Unindent => ("unindent", "Unindent selected lines"),
    Join => ("join", "Join selected lines"),
    JoinSelectSpace => ("join-select-space", "Join lines and select inserted spaces"),
    SwitchCase => ("switch-case", "Switch the case of selected text"),
    Lowercase => ("lowercase", "Convert selected text to lowercase"),
    Uppercase => ("uppercase", "Convert selected text to uppercase"),
    FlipSelections => ("flip-selections", "Swap selection anchors and cursors"),
    SplitLines => ("split-lines", "Split selections on newlines"),
    MergeSelections => ("merge-selections", "Merge all selections"),
    ExpandSelection => ("expand-selection", "Expand selections to parent syntax nodes"),
    SurroundAdd => ("surround-add", "Surround selections"),
    SurroundReplace => ("surround-replace", "Replace surrounding pairs"),
    SurroundDelete => ("surround-delete", "Delete surrounding pairs"),
    ToggleComments => ("toggle-comments", "Toggle line comments"),
    ToggleBlockComments => ("toggle-block-comments", "Toggle block comments"),
    ToggleLineComments => ("toggle-line-comments", "Toggle line comments"),
    MatchBrackets => ("match-brackets", "Move to matching brackets"),
    KeepPrimary => ("keep-primary", "Keep only the primary selection"),
    MoveDown => ("move-down", "Move down"),
    MoveLeft => ("move-left", "Move left"),
    MoveLongWordEndForward => ("move-long-word-end-forward", "Move to the next long word end"),
    MoveLongWordStartBackward => ("move-long-word-start-backward", "Move to the previous long word start"),
    MoveLongWordStartForward => ("move-long-word-start-forward", "Move to the next long word start"),
    MoveRight => ("move-right", "Move right"),
    MoveUp => ("move-up", "Move up"),
    MoveWordEndForward => ("move-word-end-forward", "Move to the next word end"),
    MoveWordStartBackward => ("move-word-start-backward", "Move to the previous word start"),
    MoveWordStartForward => ("move-word-start-forward", "Move to the next word start"),
    OpenAbove => ("open-above", "Insert lines above and enter insert mode"),
    OpenBelow => ("open-below", "Insert lines below and enter insert mode"),
    PageHalfDown => ("page-half-down", "Move down half a viewport"),
    PageHalfUp => ("page-half-up", "Move up half a viewport"),
    PasteAfter => ("paste-after", "Paste register contents after selections"),
    PasteBefore => ("paste-before", "Paste register contents before selections"),
    Redo => ("redo", "Redo edits"),
    RepeatInsert => ("repeat-insert", "Repeat the last completed insertion"),
    ReplaceCharacter => ("replace-character", "Replace selected graphemes with a character"),
    ReplaceWithYank => ("replace-with-yank", "Replace selections with register contents"),
    SearchBackward => ("search-backward", "Prompt for a backward regular expression search"),
    SearchForward => ("search-forward", "Prompt for a forward regular expression search"),
    SearchNext => ("search-next", "Find the next search match"),
    SearchPrevious => ("search-previous", "Find the previous search match"),
    SelectAll => ("select-all", "Select the whole buffer"),
    SelectLines => ("select-lines", "Select and extend complete lines"),
    SelectLinesAbove => ("select-lines-above", "Select and extend complete lines above"),
    SelectMode => ("select-mode", "Toggle selection extension mode"),
    SelectRegex => ("select-regex", "Select regular expression matches within selections"),
    SelectRegister => ("select-register", "Choose the register for the next register operation"),
    SplitRegex => ("split-regex", "Split selections on regular expression matches"),
    TextObjectAround => ("textobject-around", "Select around a text object"),
    TextObjectInside => ("textobject-inside", "Select inside a text object"),
    TillBackward => ("till-backward", "Select until before the previous occurrence of a character"),
    TillForward => ("till-forward", "Select until before the next occurrence of a character"),
    Undo => ("undo", "Undo edits"),
    Yank => ("yank", "Copy selections to a register"),
    YankToClipboard => ("yank-to-clipboard", "Copy selections to clipboard");
    Function => ("function", "function"),
    Class => ("class", "type definition"),
    Parameter => ("parameter", "argument or parameter"),
    Comment => ("comment", "comment"),
    Entry => ("entry", "data structure entry"),
    Test => ("test", "test"),
    XmlElement => ("xml-element", "XML element"),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum TextMode {
    #[default]
    Normal,
    Insert,
    Select,
    Custom(String),
}

impl TextMode {
    pub fn parse(mode: &str) -> Self {
        match mode {
            "normal" => Self::Normal,
            "insert" => Self::Insert,
            "select" => Self::Select,
            _ => Self::Custom(mode.into()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Normal => "normal",
            Self::Insert => "insert",
            Self::Select => "select",
            Self::Custom(name) => name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextPromptKind {
    Select,
    Split,
    SearchForward,
    SearchBackward,
}

impl TextPromptKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Split => "split",
            Self::SearchForward => "search",
            Self::SearchBackward => "reverse search",
        }
    }

    pub const fn prompt_label(self) -> &'static str {
        match self {
            Self::Select => "select: ",
            Self::Split => "split: ",
            Self::SearchForward => "search:",
            Self::SearchBackward => "reverse search:",
        }
    }
}

pub struct TextObjectPrompt {
    pub title: &'static str,
    pub choices: &'static [(&'static str, &'static str)],
}

#[derive(Clone, Default)]
enum PendingInput {
    #[default]
    None,
    Regex {
        kind: TextPromptKind,
        origin: TextPosition,
        input: String,
    },
    GotoWord {
        words: Vec<Range>,
        first: Option<u8>,
    },
    Find {
        direction: Direction,
        till: bool,
    },
    ReplaceCharacter,
    Register,
    TextObject(TextObject),
    SurroundAdd,
    SurroundReplace,
    SurroundDelete,
    SurroundReplaceWith(Vec<usize>),
}

impl PendingInput {
    const fn label(&self) -> &'static str {
        match self {
            Self::None => "",
            Self::Regex { kind, .. } => kind.label(),
            Self::GotoWord { .. } => "Goto word: type a two-letter label",
            Self::Find {
                direction: Direction::Forward,
                till: false,
            } => "Find forward: type a character",
            Self::Find {
                direction: Direction::Backward,
                till: false,
            } => "Find backward: type a character",
            Self::Find {
                direction: Direction::Forward,
                till: true,
            } => "Till forward: type a character",
            Self::Find {
                direction: Direction::Backward,
                till: true,
            } => "Till backward: type a character",
            Self::ReplaceCharacter => "Replace: type a character",
            Self::Register => "Register: type a name",
            Self::TextObject(TextObject::Inside) => "Inside: type a text object",
            Self::TextObject(TextObject::Around) => "Around: type a text object",
            Self::TextObject(TextObject::Movement) => "Type a text object",
            Self::SurroundAdd => "Add surround: type a delimiter",
            Self::SurroundReplace => "Replace surround: type the old delimiter",
            Self::SurroundDelete => "Delete surround: type a delimiter",
            Self::SurroundReplaceWith(_) => "Replace surround: type the new delimiter",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TextInput {
    Character(char),
    Escape,
    Enter,
    Backspace,
    Unsupported,
}

impl TextInput {
    fn parse(key: &str) -> Self {
        match key {
            "Esc" => Self::Escape,
            "Enter" | "Return" => Self::Enter,
            "Backspace" => Self::Backspace,
            "Space" => Self::Character(' '),
            _ => {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) => Self::Character(ch),
                    _ => Self::Unsupported,
                }
            }
        }
    }

    const fn character(self) -> Option<char> {
        match self {
            Self::Character(ch) => Some(ch),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Projection {
    Lines(Vec<ops::Range<usize>>),
    WrappedRows(Vec<ops::Range<usize>>),
}

#[derive(Clone, Copy, PartialEq)]
struct HorizontalLayout {
    version: u64,
    tab_width: usize,
    width: usize,
    hints_version: Option<u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum ScrollIntent {
    Follow,
    Manual,
    Jump,
}

impl From<ScrollMode> for ScrollIntent {
    fn from(mode: ScrollMode) -> Self {
        match mode {
            ScrollMode::FollowSelection => Self::Follow,
            ScrollMode::UserControlled => Self::Manual,
        }
    }
}

#[derive(Clone)]
pub struct TextView {
    selection: Selection,
    mode: TextMode,
    cursor: (usize, usize),
    scroll: usize,
    horizontal_scroll: usize,
    scroll_intent: ScrollIntent,
    wrapped: Option<wrap::Viewport>,
    viewport_width: usize,
    viewport_height: usize,
    projection: Option<Projection>,
    editable_excerpts: Option<excerpts::EditableExcerpts>,
    highlights: VisibleHighlights,
    inlay_hints: Vec<zess_protocol::InlayHint>,
    hints_version: u64,
    horizontal_layout: Option<HorizontalLayout>,
    visible_lines: ops::Range<usize>,
    count: CommandCount,
    pending: PendingInput,
    clipboard_read: Option<u64>,
    register: Option<char>,
    prompt_register: char,
    insert_recording: InsertRecording,
}

impl Default for TextView {
    fn default() -> Self {
        Self {
            selection: Selection::point(0),
            mode: TextMode::Normal,
            cursor: (0, 0),
            scroll: 0,
            horizontal_scroll: 0,
            scroll_intent: ScrollIntent::Follow,
            wrapped: None,
            viewport_width: 0,
            viewport_height: 1,
            projection: None,
            editable_excerpts: None,
            highlights: VisibleHighlights::default(),
            inlay_hints: Vec::new(),
            hints_version: 0,
            horizontal_layout: None,
            visible_lines: 0..0,
            count: CommandCount::default(),
            pending: PendingInput::None,
            clipboard_read: None,
            register: None,
            prompt_register: '/',
            insert_recording: InsertRecording::Idle,
        }
    }
}

impl TextView {
    pub const fn selection(&self) -> &Selection {
        &self.selection
    }
    pub const fn scroll(&self) -> usize {
        self.scroll
    }
    pub const fn scroll_mode(&self) -> ScrollMode {
        match self.scroll_intent {
            ScrollIntent::Follow | ScrollIntent::Jump => ScrollMode::FollowSelection,
            ScrollIntent::Manual => ScrollMode::UserControlled,
        }
    }
    pub const fn horizontal_scroll(&self) -> usize {
        self.horizontal_scroll
    }
    /// Name used by plugin keymaps and status displays.
    pub fn mode(&self) -> &str {
        self.mode.as_str()
    }
    pub fn text_mode(&self) -> TextMode {
        self.mode.clone()
    }
    pub const fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    pub const fn command_count(&self) -> CommandCount {
        self.count
    }
    pub const fn selected_register(&self) -> Option<char> {
        self.register
    }
    pub fn selection_count(&self) -> usize {
        self.selection.len()
    }
    pub const fn cursor(&self) -> (usize, usize) {
        self.cursor
    }

    fn cursor_char(&self, slice: RopeSlice) -> usize {
        if self.mode == TextMode::Insert {
            self.selection.primary().head
        } else {
            self.selection.primary().cursor(slice)
        }
    }

    fn jump_labels(&self, slice: RopeSlice) -> HashMap<usize, char> {
        let words = match &self.pending {
            PendingInput::GotoWord { words, .. } => words.as_slice(),
            _ => &[],
        };
        let labels =
            (b'a'..=b'z').flat_map(|first| (b'a'..=b'z').map(move |second| (first, second)));
        words
            .iter()
            .zip(labels)
            .flat_map(|(range, (first, second))| {
                [
                    (range.from(), char::from(first)),
                    (
                        next_grapheme_boundary(slice, range.from()),
                        char::from(second),
                    ),
                ]
            })
            .collect()
    }

    fn cancel_pending_input(&mut self, slice: RopeSlice<'_>) {
        self.clipboard_read = None;
        if let PendingInput::Regex { origin, .. } = std::mem::take(&mut self.pending) {
            self.restore_position(slice, origin);
        }
        self.count.clear();
        self.register = None;
    }
}

#[derive(Default, Debug)]
pub struct TextEffect {
    pub changed: bool,
    /// A jump changed the selection. Search previews are excluded.
    pub jumped: bool,
    pub prompt: Option<TextPromptKind>,
    pub message: Option<String>,
    pub clipboard: Option<String>,
    pub primary_clipboard: Option<String>,
    pub clipboard_read: Option<ClipboardRead>,
}

#[derive(Debug)]
pub struct ClipboardRead {
    pub id: u64,
    pub register: char,
    pub command: TextCommand,
    pub count: usize,
}

impl ClipboardRead {
    pub fn is_pending_in(&self, buffer: &TextBuffer, view: u64) -> bool {
        buffer.views.get(&view).and_then(|v| v.clipboard_read) == Some(self.id)
    }
}

pub struct RenderResult {
    /// Character positions for rendered cells, produced alongside the grapheme layout.
    pub hit_positions: Vec<Vec<usize>>,
    /// Zero-based source line at each row, with no number on continuation rows.
    pub source_lines: Vec<Option<usize>>,
    pub rows: Vec<FrameRow>,
    pub cursor: Option<(u16, u16)>,
    pub scroll: usize,
}

/// Registers are shared by all buffers belonging to one editor session.
#[derive(Clone)]
pub struct Registers {
    values: Arc<Mutex<HashMap<char, Vec<String>>>>,
    search_register: Arc<Mutex<char>>,
}

impl Registers {
    pub fn search_pattern(&self) -> Option<String> {
        let register = *self.search_register.lock().unwrap();
        self.values
            .lock()
            .unwrap()
            .get(&register)
            .and_then(|values| values.first().cloned())
    }

    pub fn set_search_pattern(&self, pattern: String) {
        self.values.lock().unwrap().insert('/', vec![pattern]);
        *self.search_register.lock().unwrap() = '/';
    }

    pub fn write(&self, register: char, values: Vec<String>) -> Result<Option<String>> {
        zess_plugin::validate_register_write(register)?;
        match register {
            '_' => {}
            '+' | '*' => {
                let contents = values.join("\n");
                self.values.lock().unwrap().insert(register, values);
                return Ok(Some(contents));
            }
            _ => {
                self.values.lock().unwrap().insert(register, values);
            }
        }
        Ok(None)
    }
}

impl Default for Registers {
    fn default() -> Self {
        Self {
            values: Arc::default(),
            search_register: Arc::new(Mutex::new('/')),
        }
    }
}

/// Completed insertions shared by the text buffers of one editor session.
#[derive(Clone, Default)]
pub struct InsertHistory(Arc<Mutex<Option<InsertReplay>>>);

#[derive(Clone)]
struct InsertReplay {
    command: TextCommand,
    count: usize,
    register: Option<char>,
    events: Vec<InsertEvent>,
}

#[derive(Clone)]
enum InsertEvent {
    Command(TextCommand),
    Input(TextInput),
    Paste(String),
}

#[derive(Clone, Default)]
enum InsertRecording {
    #[default]
    Idle,
    Recording(InsertReplay),
}

impl InsertRecording {
    fn finish(&mut self, history: &InsertHistory) {
        if let Self::Recording(mut recording) = std::mem::take(self) {
            if !matches!(
                recording.events.last(),
                Some(InsertEvent::Command(TextCommand::Escape))
            ) {
                recording
                    .events
                    .push(InsertEvent::Command(TextCommand::Escape));
            }
            *history.0.lock().unwrap() = Some(recording);
        }
    }
}

#[derive(PartialEq)]
enum InsertPlayback {
    Idle,
    Replaying,
}

#[derive(Clone, Copy, PartialEq)]
enum EditOwner {
    View(u64),
    Replica {
        client: Option<u64>,
        view: Option<u64>,
    },
}

impl EditOwner {
    const fn local(self) -> Option<u64> {
        if let Self::View(id) = self {
            Some(id)
        } else {
            None
        }
    }
    fn view_for_client(self, client: Option<u64>) -> Option<u64> {
        match self {
            Self::View(id) if client.is_none() => Some(id),
            Self::Replica {
                client: owner,
                view,
            } if owner == client => view,
            _ => None,
        }
    }
}

struct EditGroup {
    original: State,
    transaction: Transaction,
    owner: EditOwner,
}

#[derive(Default)]
enum EditTransaction {
    #[default]
    Idle,
    Active(EditGroup),
}

enum LanguageDetection {
    Automatic,
    Explicit,
}

struct SavedFile {
    target: PathBuf,
    contents: Rope,
}

/// A selection that follows transactions without keeping the buffer or a view alive.
#[derive(Clone)]
pub struct TrackedSelection(Arc<Mutex<Selection>>);

impl TrackedSelection {
    pub fn selection(&self) -> Selection {
        self.0
            .lock()
            .expect("only selection mapping locks this value")
            .clone()
    }
}

impl PartialEq for TrackedSelection {
    fn eq(&self, other: &Self) -> bool {
        self.selection() == other.selection()
    }
}

pub struct TextBuffer {
    syntax_provider: Arc<dyn SyntaxProvider>,
    filesystem: Arc<dyn FileSystem>,
    rope: Rope,
    line_ending: LineEnding,
    line_width: Option<(u64, usize, usize)>,
    preview_wrap: Option<PreviewWrap>,
    path: Option<PathBuf>,
    version: u64,
    line_structure_version: u64,
    document_version: u64,
    recorded_changes: Option<Vec<document::RecordedStep>>,
    history: History,
    project_revisions: BTreeMap<usize, Arc<zess_protocol::ProjectTransactionId>>,
    saved_revision: usize,
    saved_file: Option<SavedFile>,
    group: EditTransaction,
    views: HashMap<u64, TextView>,
    tracked: Vec<std::sync::Weak<Mutex<Selection>>>,
    registers: Registers,
    insert_history: InsertHistory,
    insert_playback: InsertPlayback,
    clipboard_input: Option<(char, String)>,
    readonly: bool,
    language: Option<LanguageAttachment>,
    language_detection: LanguageDetection,
}

fn jump_words(
    slice: RopeSlice<'_>,
    bounds: ops::Range<usize>,
    cursor: usize,
    direction: Direction,
) -> impl Iterator<Item = Range> + '_ {
    let cursor_visible = bounds.contains(&cursor);
    let start = bounds.start;
    let cursor = cursor.clamp(start, bounds.end) - start;
    let slice = slice.slice(bounds);
    let forward = direction == Direction::Forward;
    let mut range = Range::point(cursor);
    if cursor_visible && slice.get_char(cursor).is_some_and(|ch| !ch.is_whitespace()) {
        if forward {
            let end = movement::move_next_word_end(slice, range, 1);
            if end.anchor == cursor {
                range = end;
            }
        } else {
            let start = movement::move_prev_word_start(slice, range, 1);
            if start.anchor == next_grapheme_boundary(slice, cursor) {
                range = start;
            }
        }
    }
    std::iter::from_fn(move || {
        while if forward {
            range.head < slice.len_chars()
        } else {
            range.head > 0
        } {
            if forward {
                range = movement::move_next_word_end(slice, range, 1);
                if slice
                    .slice(..range.head)
                    .graphemes_rev()
                    .take(2)
                    .take_while(|g| g.chars().all(char_is_word))
                    .count()
                    == 2
                {
                    range.anchor += slice
                        .chars_at(range.anchor)
                        .take_while(|&ch| !char_is_word(ch))
                        .count();
                    return Some(Range::new(start + range.anchor, start + range.head));
                }
            } else {
                range = movement::move_prev_word_start(slice, range, 1);
                if slice
                    .slice(range.head..)
                    .graphemes()
                    .take(2)
                    .take_while(|g| g.chars().all(char_is_word))
                    .count()
                    == 2
                {
                    range.anchor -= slice
                        .chars_at(range.anchor)
                        .reversed()
                        .take_while(|&ch| !char_is_word(ch))
                        .count();
                    return Some(Range::new(start + range.anchor, start + range.head));
                }
            }
        }
        None
    })
}

impl TextBuffer {
    pub fn new(text: &str) -> Self {
        Self::with_filesystem(text, Arc::new(NativeFileSystem))
    }

    pub fn with_filesystem(text: &str, filesystem: Arc<dyn FileSystem>) -> Self {
        Self::with_capabilities(text, filesystem, HelixSyntaxProvider::shared())
    }

    fn with_rope(
        rope: Rope,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        let line_ending = auto_detect_line_ending(&rope).unwrap_or(LineEnding::LF);
        Self {
            syntax_provider,
            filesystem,
            rope,
            line_ending,
            line_width: None,
            preview_wrap: None,
            path: None,
            version: 0,
            line_structure_version: 0,
            document_version: 0,
            recorded_changes: None,
            history: History::default(),
            project_revisions: BTreeMap::new(),
            saved_revision: 0,
            saved_file: None,
            group: EditTransaction::Idle,
            views: HashMap::new(),
            tracked: Vec::new(),
            registers: Registers::default(),
            insert_history: InsertHistory::default(),
            insert_playback: InsertPlayback::Idle,
            clipboard_input: None,
            readonly: false,
            language: None,
            language_detection: LanguageDetection::Automatic,
        }
    }

    pub fn with_capabilities(
        text: &str,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        Self::with_rope(Rope::from_str(text), filesystem, syntax_provider)
    }

    pub fn new_with_path(text: &str, path: &Path) -> Self {
        Self::new_with_path_and_filesystem(text, path, Arc::new(NativeFileSystem))
    }

    pub fn new_with_path_and_filesystem(
        text: &str,
        path: &Path,
        filesystem: Arc<dyn FileSystem>,
    ) -> Self {
        Self::new_with_path_and_capabilities(text, path, filesystem, HelixSyntaxProvider::shared())
    }

    fn from_rope_at_path(
        rope: Rope,
        path: &Path,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        let mut buffer = Self::with_rope(rope, filesystem, syntax_provider);
        buffer.path = Some(path.to_owned());
        buffer.language = buffer.detect_language(path);
        buffer
    }

    pub fn new_with_path_and_capabilities(
        text: &str,
        path: &Path,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        Self::from_rope_at_path(Rope::from_str(text), path, filesystem, syntax_provider)
    }

    /// Matches a remote filename against the local syntax catalog without resolving the workspace path.
    pub fn new_remote_preview(text: &str, path: &Path) -> Self {
        let provider = HelixSyntaxProvider::shared();
        let language = provider.language_for_filename(path);
        let mut buffer =
            Self::with_capabilities(text, Arc::new(NativeFileSystem), provider.clone());
        if let Some(language) = language {
            let mut attachment = LanguageAttachment::new(language, provider);
            attachment.request();
            buffer.language = Some(attachment);
        }
        buffer.readonly = true;
        buffer
    }

    /// Builds a preview whose initial syntax parsing runs outside the UI thread.
    pub fn new_preview_with_path(text: &str, path: &Path) -> Self {
        Self::new_preview_with_capabilities(
            text,
            path,
            Arc::new(NativeFileSystem),
            HelixSyntaxProvider::shared(),
        )
    }

    pub fn new_preview_with_capabilities(
        text: &str,
        path: &Path,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        let mut buffer =
            Self::new_with_path_and_capabilities(text, path, filesystem, syntax_provider);
        if let Some(language) = &mut buffer.language {
            language.request();
        }
        buffer
    }

    /// Adopts completed background syntax and reports a change requiring redraw.
    pub fn poll_syntax(&mut self) -> bool {
        self.language
            .as_mut()
            .is_some_and(|language| language.poll(&self.rope))
    }

    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_filesystem(path, Arc::new(NativeFileSystem))
    }

    pub fn open_with_filesystem(path: &Path, filesystem: Arc<dyn FileSystem>) -> Result<Self> {
        Self::open_with_capabilities(path, filesystem, HelixSyntaxProvider::shared())
    }

    /// Opens a document from contents already read at the resolved file path.
    pub fn from_saved_file(
        path: &Path,
        target: PathBuf,
        contents: Rope,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        let mut buffer = Self::from_rope_at_path(contents, path, filesystem, syntax_provider);
        buffer.saved_file = Some(SavedFile {
            target,
            contents: buffer.rope.clone(),
        });
        buffer
    }

    pub fn open_with_capabilities(
        path: &Path,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Result<Self> {
        match filesystem.read_text_file(path) {
            Ok((target, contents)) => Ok(Self::from_saved_file(
                path,
                target,
                Rope::from_str(&contents),
                filesystem,
                syntax_provider,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(
                Self::new_with_path_and_capabilities("", path, filesystem, syntax_provider),
            ),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn restart_draft(&self) -> RestartDraft {
        let source = match (&self.path, &self.saved_file) {
            (Some(path), Some(file)) => DraftSource::Saved {
                path: path.clone(),
                target: file.target.clone(),
                contents: file.contents.to_string(),
            },
            (Some(path), None) => DraftSource::New(path.clone()),
            (None, _) => DraftSource::Scratch,
        };
        RestartDraft {
            text: self.text(),
            source,
        }
    }

    pub fn from_restart_draft(
        draft: RestartDraft,
        filesystem: Arc<dyn FileSystem>,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Self {
        let mut buffer = Self::with_capabilities(&draft.text, filesystem, syntax_provider);
        buffer.saved_revision = usize::MAX;
        let path = match draft.source {
            DraftSource::Scratch => return buffer,
            DraftSource::New(path) => path,
            DraftSource::Saved {
                path,
                target,
                contents,
            } => {
                buffer.saved_file = Some(SavedFile {
                    target,
                    contents: Rope::from_str(&contents),
                });
                path
            }
        };
        buffer.language = buffer.detect_language(&path);
        buffer.path = Some(path);
        buffer
    }

    pub fn save(&mut self, path: Option<&Path>) -> Result<()> {
        let path = path
            .or(self.path.as_deref())
            .context("buffer has no file name")?
            .to_owned();
        let previous = self.saved_file.as_ref().filter(|file| {
            self.path.as_ref() == Some(&path)
                || self
                    .filesystem
                    .canonicalize(&path)
                    .is_ok_and(|target| target == file.target)
        });
        let previous_contents = previous.map(|file| file.contents.to_string());
        let previous = previous
            .zip(previous_contents.as_ref())
            .map(|(file, contents)| (file.target.as_path(), contents.as_bytes()));
        let target = self
            .filesystem
            .save_file(&path, previous, self.text().as_bytes())
            .with_context(|| format!("write {}", path.display()))?;

        self.commit_group();
        if matches!(self.language_detection, LanguageDetection::Automatic) {
            let detected = self.detect_language(&path);
            if detected.as_ref().map(LanguageAttachment::id) != self.language_id() {
                self.language = detected;
                self.invalidate_language_layout();
            }
        }
        self.path = Some(path);
        self.mark_history_saved(self.history_revision());
        self.saved_file = Some(SavedFile {
            target,
            contents: self.rope.clone(),
        });

        Ok(())
    }

    pub fn reload(&mut self, id: u64) -> Result<()> {
        let path = self.path.as_deref().context("buffer has no file name")?;
        let (target, contents) = self
            .filesystem
            .read_text_file(path)
            .with_context(|| format!("read {}", path.display()))?;
        self.ensure_view(id);
        self.reload_with_selection(target, &contents, self.views[&id].selection.clone());
        Ok(())
    }

    /// Reopens the file without retaining edits in undo or redo history.
    pub fn discard_changes(&mut self) -> Result<()> {
        let path = self.path().context("buffer has no file name")?;
        let mut fresh = Self::open_with_capabilities(
            path,
            self.filesystem.clone(),
            self.syntax_provider.clone(),
        )?;
        fresh.version = self.version + 1;
        fresh.line_structure_version = fresh.version;
        fresh.document_version = self.document_version + 1;
        fresh.registers = self.registers.clone();
        fresh.insert_history = self.insert_history.clone();
        for &id in self.views.keys() {
            fresh.ensure_view(id);
        }
        *self = fresh;
        Ok(())
    }

    /// Applies a disk snapshot to every attached view, including hidden buffers.
    pub fn reload_contents(&mut self, target: PathBuf, contents: &str) {
        let selection = self
            .views
            .iter()
            .min_by_key(|(id, _)| *id)
            .map_or_else(|| Selection::point(0), |(_, view)| view.selection.clone());
        self.reload_with_selection(target, contents, selection);
    }

    fn reload_with_selection(&mut self, target: PathBuf, contents: &str, selection: Selection) {
        self.replace_contents(contents, selection);
        self.mark_history_saved(self.history_revision());
        self.saved_file = Some(SavedFile {
            target,
            contents: self.rope.clone(),
        });
    }

    pub fn text(&self) -> String {
        self.rope.to_string()
    }
    pub const fn rope(&self) -> &Rope {
        &self.rope
    }
    pub fn modified(&self) -> bool {
        self.history_revision() != self.saved_revision || self.has_pending_history()
    }
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
    pub const fn has_saved_file_snapshot(&self) -> bool {
        self.saved_file.is_some()
    }
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Whether all edits since this buffer revision preserved the line mapping.
    pub const fn preserves_lines_since(&self, version: u64) -> bool {
        self.line_structure_version <= version
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn line_to_char(&self, line: usize) -> usize {
        self.rope.line_to_char(line)
    }

    pub fn grapheme_end(&self, offset: usize) -> usize {
        next_grapheme_boundary(self.rope.slice(..), offset)
    }

    pub fn previous_grapheme_boundary(&self, offset: usize) -> usize {
        prev_grapheme_boundary(self.rope.slice(..), offset)
    }

    pub fn selection_anchor(&self, id: u64) -> usize {
        let range = self.view(id).selection().primary();
        if range.head < range.anchor {
            prev_grapheme_boundary(self.rope.slice(..), range.anchor)
        } else {
            range.anchor
        }
    }

    pub fn view(&self, id: u64) -> &TextView {
        &self.views[&id]
    }

    pub fn push_command_count(&mut self, id: u64, digit: u8) {
        self.ensure_view(id);
        self.views.get_mut(&id).unwrap().count.push(digit);
    }

    /// Changes editing mode and clears any partially entered operation.
    pub fn set_mode(&mut self, id: u64, mode: &str) -> Result<()> {
        self.set_text_mode(id, TextMode::parse(mode))
    }

    pub fn set_text_mode(&mut self, id: u64, mode: TextMode) -> Result<()> {
        self.ensure_view(id);

        let is_insert = mode == TextMode::Insert;
        if self.readonly && is_insert {
            anyhow::bail!("buffer is read-only");
        }
        let view = &self.views[&id];
        let was_insert = view.mode == TextMode::Insert;
        if is_insert
            && !was_insert
            && let Some(excerpts) = &view.editable_excerpts
        {
            excerpts.check_selection(self.rope.slice(..), &view.selection)?;
        }
        self.cancel_pending_command(id);

        if !is_insert {
            self.commit_group();
        } else if !was_insert {
            self.begin_group(id);
        }

        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();

        if was_insert && mode == TextMode::Normal {
            view.selection = view
                .selection
                .clone()
                .transform(|range| Range::point(prev_grapheme_boundary(slice, range.head)))
                .ensure_invariants(slice);
        } else if was_insert && !is_insert {
            view.selection = view.selection.clone().ensure_invariants(slice);
        } else if !was_insert && is_insert {
            view.selection = view
                .selection
                .clone()
                .transform(|range| Range::point(range.from()));
        }

        view.mode = mode;
        view.pending = PendingInput::None;
        view.count = CommandCount::default();
        view.register = None;
        if self.insert_playback == InsertPlayback::Idle {
            if was_insert && !is_insert {
                view.insert_recording.finish(&self.insert_history);
            } else if !was_insert && is_insert {
                view.insert_recording = InsertRecording::Recording(InsertReplay {
                    command: TextCommand::Insert,
                    count: 1,
                    register: None,
                    events: Vec::new(),
                });
            }
        }
        self.refresh_cursors();

        Ok(())
    }

    pub fn has_pending_input(&self, id: u64) -> bool {
        self.views
            .get(&id)
            .is_some_and(|view| !matches!(view.pending, PendingInput::None))
    }

    /// Choosing a complete word label is the first input that can move the selection.
    pub fn awaiting_word_target(&self, id: u64) -> bool {
        matches!(
            self.views.get(&id).map(|view| &view.pending),
            Some(PendingInput::GotoWord { first: Some(_), .. })
        )
    }

    pub fn pending_prompt(&self, id: u64) -> Option<TextPromptKind> {
        match &self.views.get(&id)?.pending {
            PendingInput::Regex { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    pub fn pending_text_object(&self, id: u64) -> Option<TextObjectPrompt> {
        let title = match self.views.get(&id)?.pending {
            PendingInput::TextObject(TextObject::Inside) => "Match inside",
            PendingInput::TextObject(TextObject::Around) => "Match around",
            _ => return None,
        };
        Some(TextObjectPrompt {
            title,
            choices: &[
                ("w", "Word"),
                ("W", "WORD"),
                ("p", "Paragraph"),
                ("() [] {} <>", "Either bracket in a pair"),
                ("\" ' `", "Quotes"),
                ("…", "Other characters used as pairs"),
            ],
        })
    }

    /// Cancels pending input, restoring the selection from before a pattern preview.
    pub fn cancel_pending_command(&mut self, id: u64) {
        if let Some(view) = self.views.get_mut(&id) {
            view.cancel_pending_input(self.rope.slice(..));
        }
        self.refresh_cursors();
    }

    pub fn pending_input(&self, id: u64) -> String {
        let Some(view) = self.views.get(&id) else {
            return String::new();
        };
        let label = match &view.pending {
            PendingInput::None => {
                return view
                    .register
                    .map_or_else(String::new, |register| format!("Register \"{register}"));
            }
            PendingInput::GotoWord {
                first: Some(first), ..
            } => format!(
                "Goto word: {}_ (type the second letter)",
                char::from(b'a' + first)
            ),
            _ => view.pending.label().to_owned(),
        };
        format!("{label} · {} to cancel", zess_ui::KeyLabel("Esc"))
    }

    pub fn replace_readonly(&mut self, contents: &str) -> Result<()> {
        if !self.readonly {
            anyhow::bail!("cannot replace contents of a writable text buffer");
        }

        if self.rope == contents {
            return Ok(());
        }

        let old_slice = self.rope.slice(..);
        let new_rope = Rope::from_str(contents);
        let new_slice = new_rope.slice(..);
        let remap_position = |position: usize| {
            let old_row = old_slice.char_to_line(position.min(old_slice.len_chars()));
            let old_column = position.saturating_sub(old_slice.line_to_char(old_row));
            let row = old_row.min(new_slice.len_lines().saturating_sub(1));
            let start = new_slice.line_to_char(row);
            let line = new_slice.line(row).to_string();
            let line_length = line.trim_end_matches(['\r', '\n']).chars().count();

            start + old_column.min(line_length)
        };

        let remap = |selection: &Selection| {
            let ranges = selection
                .iter()
                .map(|range| Range::new(remap_position(range.anchor), remap_position(range.head)))
                .collect();
            Selection::new(ranges, selection.primary_index()).ensure_invariants(new_slice)
        };
        for view in self.views.values_mut() {
            view.cancel_pending_input(self.rope.slice(..));
            view.highlights.clear();
            view.inlay_hints.clear();
            view.take_jump();
            view.selection = remap(&view.selection);
            view.scroll = view.scroll.min(new_slice.len_lines().saturating_sub(1));
        }

        Self::map_tracked_selections(&mut self.tracked, remap);
        if let Some(language) = &mut self.language {
            let transaction = Transaction::change(
                &self.rope,
                std::iter::once((0, self.rope.len_chars(), Some(contents.into()))),
            );
            language.update(&self.rope, transaction.changes());
        }
        self.rope = new_rope;
        self.version += 1;
        self.line_structure_version = self.version;
        self.document_version += 1;
        self.refresh_cursors();

        Ok(())
    }

    pub fn set_registers(&mut self, registers: Registers) {
        self.registers = registers;
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "completing the pending clipboard read consumes its one-use request"
    )]
    pub fn complete_clipboard_read(
        &mut self,
        id: u64,
        read: ClipboardRead,
        text: String,
    ) -> Result<TextEffect> {
        anyhow::ensure!(
            read.is_pending_in(self, id),
            "clipboard input context changed"
        );
        let view = self.views.get_mut(&id).unwrap();
        view.clipboard_read = None;
        anyhow::ensure!(
            !self.readonly
                || !matches!(
                    read.command,
                    TextCommand::PasteAfter
                        | TextCommand::PasteBefore
                        | TextCommand::ReplaceWithYank
                ),
            "buffer is read-only"
        );
        view.register = Some(read.register);
        view.count = read.count.into();
        self.clipboard_input = Some((read.register, text));
        let result = self.execute(id, read.command);
        let (register, text) = self
            .clipboard_input
            .take()
            .expect("the clipboard command borrows the supplied input");
        if result.is_ok() {
            self.registers
                .values
                .lock()
                .unwrap()
                .insert(register, vec![text]);
        }
        result
    }

    pub fn set_insert_history(&mut self, history: InsertHistory) {
        self.insert_history = history;
    }

    pub fn set_readonly(&mut self, readonly: bool) {
        self.commit_group();
        self.readonly = readonly;

        if readonly {
            let slice = self.rope.slice(..);

            for view in self.views.values_mut() {
                view.cancel_pending_input(self.rope.slice(..));
                view.insert_recording = InsertRecording::Idle;
                view.mode = TextMode::Normal;
                view.selection = view.selection.clone().ensure_invariants(slice);
            }
            self.refresh_cursors();
        }
    }

    /// Previews patterns against the selection captured when the prompt opened.
    pub fn preview_prompt(
        &mut self,
        id: u64,
        prompt: TextPromptKind,
        value: &str,
    ) -> Result<TextEffect> {
        self.ensure_view(id);
        if self.pending_prompt(id) != Some(prompt) {
            return Ok(TextEffect::default());
        }
        let view = self.views.get_mut(&id).unwrap();
        if let PendingInput::Regex { origin, .. } = &view.pending {
            view.restore_position(self.rope.slice(..), origin.clone());
        }
        if !value.is_empty()
            && let Ok(regex) = self.build_regex(value)
        {
            let movement = if self.views[&id].mode == TextMode::Select {
                Movement::Extend
            } else {
                Movement::Move
            };
            let _ = self.regex_selection(id, prompt, &regex, movement);
        }
        self.refresh_cursors();
        Ok(TextEffect::default())
    }

    pub fn submit_prompt(
        &mut self,
        id: u64,
        prompt: TextPromptKind,
        value: &str,
    ) -> Result<TextEffect> {
        self.ensure_view(id);
        anyhow::ensure!(
            self.pending_prompt(id) == Some(prompt),
            "text prompt is no longer active"
        );

        let view = self.views.get_mut(&id).unwrap();
        if let PendingInput::Regex { origin, .. } = &view.pending {
            view.restore_position(self.rope.slice(..), origin.clone());
        }
        let register = view.prompt_register;
        let result = if value.is_empty() {
            Ok(())
        } else {
            let movement = if self.views[&id].mode == TextMode::Select {
                Movement::Extend
            } else {
                Movement::Move
            };
            self.build_regex(value)
                .and_then(|regex| self.regex_selection(id, prompt, &regex, movement))
        };
        self.refresh_cursors();
        result?;
        let clipboard = self.write_register(register, vec![value.into()])?;
        let view = self.views.get_mut(&id).unwrap();
        let jumped = match std::mem::take(&mut view.pending) {
            PendingInput::Regex {
                kind: TextPromptKind::SearchForward | TextPromptKind::SearchBackward,
                origin,
                ..
            } => {
                *self.registers.search_register.lock().unwrap() = register;
                origin.selection != view.selection
            }
            _ => false,
        };
        if jumped {
            view.scroll_intent = ScrollIntent::Jump;
        }
        Ok(TextEffect {
            jumped,
            clipboard: if register == '*' {
                None
            } else {
                clipboard.clone()
            },
            primary_clipboard: if register == '*' { clipboard } else { None },
            ..TextEffect::default()
        })
    }

    pub fn track_selection(&mut self, selection: Selection) -> TrackedSelection {
        let tracked = TrackedSelection(Arc::new(Mutex::new(selection)));
        self.tracked.retain(|entry| entry.strong_count() != 0);
        self.tracked.push(Arc::downgrade(&tracked.0));
        tracked
    }

    fn map_tracked_selections(
        tracked: &mut Vec<std::sync::Weak<Mutex<Selection>>>,
        map: impl Fn(&Selection) -> Selection,
    ) {
        tracked.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            let mut selection = entry
                .lock()
                .expect("only selection mapping locks this value");
            *selection = map(&selection);
            true
        });
    }

    pub fn restore_selection(&mut self, id: u64, selection: Selection) {
        self.ensure_view(id);
        self.commit_group();
        self.cancel_pending_command(id);
        let view = self.views.get_mut(&id).unwrap();
        let selection = selection.ensure_invariants(self.rope.slice(..));
        if !view.selection_is_visible(self.rope.slice(..), &selection) {
            return;
        }
        view.selection = selection;
        view.scroll_intent = ScrollIntent::Follow;
        self.refresh_cursors();
    }

    pub fn ensure_view(&mut self, id: u64) {
        let slice = self.rope.slice(..);

        self.views.entry(id).or_insert_with(|| TextView {
            selection: Selection::point(0).ensure_invariants(slice),
            ..TextView::default()
        });
    }

    pub fn remove_view(&mut self, id: u64) {
        if matches!(&self.group, EditTransaction::Active(group) if group.owner == EditOwner::View(id))
        {
            self.commit_group();
        }

        self.views.remove(&id);
    }

    /// Moves a view and its open edit group, replacing any view at the destination.
    pub fn move_view(&mut self, from: u64, to: u64) {
        if from == to {
            return;
        }
        let Some(view) = self.views.remove(&from) else {
            return;
        };
        self.remove_view(to);
        if let EditTransaction::Active(group) = &mut self.group
            && group.owner == EditOwner::View(from)
        {
            group.owner = EditOwner::View(to);
        }
        self.views.insert(to, view);
    }

    /// Shares the current rope and preserves one view for rendering after further edits.
    /// The snapshot has no editing history or parser job of its own.
    #[must_use]
    pub fn readonly_snapshot(&self, view: u64) -> Self {
        let mut snapshot = Self::with_rope(
            self.rope.clone(),
            self.filesystem.clone(),
            self.syntax_provider.clone(),
        );
        snapshot.readonly = true;
        snapshot.version = self.version;
        snapshot.line_structure_version = self.line_structure_version;
        snapshot.language = self
            .language
            .as_ref()
            .map(LanguageAttachment::without_syntax);
        snapshot.ensure_view(view);
        snapshot.refresh_render_snapshot(self, view);
        snapshot
    }

    /// Refreshes this read-only snapshot from the same source buffer's current text and view.
    pub fn refresh_render_snapshot(&mut self, source: &Self, id: u64) {
        assert!(self.readonly, "only read-only snapshots can be refreshed");
        if self.version != source.version {
            self.rope = source.rope.clone();
            self.version = source.version;
            self.line_structure_version = source.line_structure_version;
        }
        let Some(view) = source.views.get(&id) else {
            return;
        };
        let target = self.views.entry(id).or_default();
        target.selection.clone_from(&view.selection);
        target.mode.clone_from(&view.mode);
        target.cursor = view.cursor;
        target.scroll = view.scroll;
        target.scroll_intent = view.scroll_intent;
        target.horizontal_scroll = view.horizontal_scroll;
        target.horizontal_layout = view.horizontal_layout;
        target.highlights.copy_from(&view.highlights);
        target.viewport_width = view.viewport_width;
        target.viewport_height = view.viewport_height;
    }

    pub fn clone_view(&mut self, from: u64, to: u64) {
        self.ensure_view(from);

        let view = self.views[&from].clone();

        self.views.insert(
            to,
            TextView {
                mode: TextMode::Normal,
                pending: PendingInput::None,
                clipboard_read: None,
                insert_recording: InsertRecording::Idle,
                selection: view
                    .selection
                    .clone()
                    .ensure_invariants(self.rope.slice(..)),
                inlay_hints: Vec::new(),
                hints_version: view.hints_version + 1,
                visible_lines: 0..0,
                ..view
            },
        );
    }

    /// Returns the visual column a vertical motion should preserve across short lines.
    pub fn vertical_column(&self, id: u64) -> u32 {
        let range = self.view(id).selection().primary();
        if let Some((_, column)) = range.old_visual_position {
            return column;
        }
        let slice = self.rope.slice(..);
        let cursor = range.cursor(slice);
        let (position, _) = helix_core::visual_offset_from_block(
            slice,
            slice.line_to_char(slice.char_to_line(cursor)),
            cursor,
            &TextFormat::default(),
            &TextAnnotations::default(),
        );
        u32::try_from(position.col).unwrap_or(u32::MAX)
    }

    /// Continues a vertical motion from another buffer at the requested visual column.
    pub fn goto_vertical_line(&mut self, id: u64, line: usize, column: u32) {
        let target = self.vertical_target(line, column);
        let extend = self.view(id).text_mode() == TextMode::Select;
        self.select_at(id, target.cursor(self.rope.slice(..)), extend);
        self.views
            .get_mut(&id)
            .unwrap()
            .selection
            .primary_mut()
            .old_visual_position = target.old_visual_position;
    }

    pub fn vertical_offset(&self, line: usize, column: u32) -> usize {
        self.vertical_target(line, column)
            .cursor(self.rope.slice(..))
    }

    fn vertical_target(&self, line: usize, column: u32) -> Range {
        let slice = self.rope.slice(..);
        let mut range = Range::point(slice.line_to_char(line));
        range.old_visual_position = Some((0, column));
        // Let Helix clamp the column at the line ending just as it does for j/k.
        movement::move_vertically(
            slice,
            range,
            Direction::Forward,
            0,
            Movement::Move,
            &TextFormat::default(),
            &mut TextAnnotations::default(),
        )
    }

    pub fn jump_to_line(&mut self, id: u64, line: usize) {
        self.select_line_start(id, line, ScrollIntent::Jump);
    }

    pub fn goto_line(&mut self, id: u64, line: usize) {
        self.select_line_start(id, line, ScrollIntent::Follow);
    }

    fn select_line_start(&mut self, id: u64, line: usize, intent: ScrollIntent) {
        self.ensure_view(id);

        let pos = self
            .rope
            .line_to_char(line.min(self.rope.len_lines().saturating_sub(1)));
        let selection = Selection::point(pos).ensure_invariants(self.rope.slice(..));

        let view = self.views.get_mut(&id).unwrap();
        if !view.selection_is_visible(self.rope.slice(..), &selection) {
            return;
        }
        view.selection = selection;
        view.scroll_intent = intent;
        self.refresh_cursors();
    }

    pub fn file_references(&self, id: u64) -> Vec<String> {
        let Some(view) = self.views.get(&id) else {
            return Vec::new();
        };
        let text = self.rope.slice(..);
        if view.check_visible_selection(text).is_err() {
            return Vec::new();
        }
        let selection = view.selection();
        if selection.len() == 1 && selection.primary().len() <= 1 {
            let range = selection.primary();
            let cursor = text.char_to_byte(range.cursor(text));
            let line = text.byte_to_line(cursor);
            let lookaround = 1000;
            let start = text
                .line_to_byte(line)
                .max(text.floor_char_boundary(cursor.saturating_sub(lookaround)));
            let end = text
                .line_to_byte(line + 1)
                .min(text.ceil_char_boundary((cursor + lookaround).min(text.len_bytes())));
            let nearby = text.byte_slice(start..end);
            let path = helix_stdx::path::find_paths(nearby, true)
                .take_while(|path| start + path.start <= cursor + 1)
                .find_map(|mut path| {
                    let mut suffix = nearby.byte_slice(path.end..).bytes().peekable();
                    // Include a position suffix so the cursor can also sit on its digits.
                    for _ in 0..2 {
                        if suffix.next() != Some(b':') {
                            break;
                        }
                        let mut digits = 0;
                        while suffix.peek().is_some_and(u8::is_ascii_digit) {
                            suffix.next();
                            digits += 1;
                        }
                        if digits == 0 {
                            break;
                        }
                        path.end += digits + 1;
                    }
                    (cursor <= start + path.end).then(|| nearby.byte_slice(path).to_string())
                });
            if let Some(path) = path {
                return vec![path];
            }
        }
        selection
            .iter()
            .filter_map(|range| {
                let fragment = range.fragment(text);
                let path = fragment.trim();
                (!path.is_empty()).then(|| path.to_owned())
            })
            .collect()
    }

    pub fn selections(&self, id: u64) -> Vec<Cursor> {
        let Some(view) = self.views.get(&id) else {
            return Vec::new();
        };
        let slice = self.rope.slice(..);
        if view.check_visible_selection(slice).is_err() {
            return Vec::new();
        }

        view.selection
            .iter()
            .map(|range| {
                let pos = range.cursor(slice);
                let row = slice.char_to_line(pos);
                let anchor = if range.anchor > range.head {
                    prev_grapheme_boundary(slice, range.anchor)
                } else {
                    range.anchor
                };
                let anchor_row = slice.char_to_line(anchor);

                Cursor {
                    row,
                    column: pos - slice.line_to_char(row),
                    anchor_row,
                    anchor_column: anchor - slice.line_to_char(anchor_row),
                }
            })
            .collect()
    }

    pub fn set_selections(&mut self, id: u64, cursors: &[Cursor], primary: usize) {
        self.ensure_view(id);

        if cursors.is_empty() {
            return;
        }

        let slice = self.rope.slice(..);
        let position = |row: usize, col: usize| {
            let row = row.min(slice.len_lines() - 1);
            let start = slice.line_to_char(row);
            let line = slice.line(row);
            let length = line
                .to_string()
                .trim_end_matches(['\r', '\n'])
                .chars()
                .count();

            start + col.min(length)
        };
        let ranges = cursors
            .iter()
            .map(|cursor| {
                Range::point(position(cursor.anchor_row, cursor.anchor_column)).put_cursor(
                    slice,
                    position(cursor.row, cursor.column),
                    true,
                )
            })
            .collect();

        let view = self.views.get_mut(&id).unwrap();
        let selection =
            Selection::new(ranges, primary.min(cursors.len() - 1)).ensure_invariants(slice);
        if !view.selection_is_visible(slice, &selection) {
            return;
        }
        view.selection = selection;
        view.take_jump();
        self.refresh_cursors();
    }

    fn refresh_cursors(&mut self) {
        let slice = self.rope.slice(..);

        for view in self.views.values_mut() {
            view.constrain_selection(slice);
            let pos = view.cursor_char(slice).min(slice.len_chars());
            let row = slice.char_to_line(pos);

            view.cursor = (row, pos - slice.line_to_char(row));
        }
    }

    fn begin_group(&mut self, id: u64) {
        if matches!(&self.group, EditTransaction::Active(group) if group.owner != EditOwner::View(id))
        {
            self.commit_group();
        }

        if matches!(self.group, EditTransaction::Idle) {
            self.group = EditTransaction::Active(EditGroup {
                original: State {
                    doc: self.rope.clone(),
                    selection: self.views[&id].selection.clone(),
                },
                transaction: Transaction::new(&self.rope),
                owner: EditOwner::View(id),
            });
        }
    }

    fn commit_group(&mut self) {
        if let EditTransaction::Active(group) = std::mem::take(&mut self.group)
            && !group.transaction.changes().is_empty()
        {
            let selection = group
                .owner
                .local()
                .and_then(|id| self.views.get(&id))
                .map_or_else(
                    || {
                        group
                            .original
                            .selection
                            .clone()
                            .map(group.transaction.changes())
                    },
                    |view| view.selection.clone(),
                );

            if let Some(steps) = &mut self.recorded_changes {
                steps.push(document::RecordedStep::History(
                    zess_protocol::document::DocumentHistoryAction::Commit {
                        before: document::selection_state(&group.original.selection),
                        after: document::selection_state(&selection),
                    },
                ));
            }
            self.commit_revision(
                &group.transaction.with_selection(selection),
                &group.original,
            );
            self.document_version += 1;
        }
    }

    fn apply(
        &mut self,
        id: u64,
        transaction: Transaction,
        selection: Option<Selection>,
    ) -> Result<()> {
        self.apply_with(id, transaction, selection, |_| Ok(()))
    }

    fn apply_as_group(&mut self, id: u64, transaction: Transaction) -> Result<()> {
        self.apply_with(id, transaction, None, |buffer| {
            buffer.commit_group();
            Ok(())
        })?;
        self.commit_group();
        Ok(())
    }

    fn apply_with<T>(
        &mut self,
        id: u64,
        transaction: Transaction,
        selection: Option<Selection>,
        prepare: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        anyhow::ensure!(!self.readonly, "buffer is read-only");
        let view = &self.views[&id];
        if let Some(excerpts) = &view.editable_excerpts {
            excerpts.check_selection(self.rope.slice(..), &view.selection)?;
            excerpts.check_transaction(&transaction)?;
        }
        let result = prepare(self)?;

        self.begin_group(id);
        if let Some(steps) = &mut self.recorded_changes
            && !transaction.changes().is_empty()
        {
            let EditTransaction::Active(group) = &self.group else {
                unreachable!()
            };
            let origin = group.transaction.changes().is_empty().then(|| {
                zess_protocol::document::DocumentOrigin {
                    view_id: id,
                    selection: document::selection_state(&group.original.selection),
                }
            });
            document::record_edit(steps, &transaction, origin);
        }
        self.apply_without_history(Some(id), &transaction, selection);

        let EditTransaction::Active(group) = &mut self.group else {
            unreachable!("begin_group creates an active transaction");
        };

        group.transaction = group.transaction.clone().compose(transaction);
        Ok(result)
    }

    // Equal line counts alone miss deletions followed by insertions elsewhere.
    // A replacement can include its own trailing newline without moving a line.
    fn inserts_line_break(&self, transaction: &Transaction) -> bool {
        let changes = transaction.changes().changes();
        let mut position = 0;
        for (i, change) in changes.iter().enumerate() {
            match change {
                Operation::Retain(count) | Operation::Delete(count) => position += count,
                Operation::Insert(text) => {
                    let Some((_, rest)) = text.split_once('\n') else {
                        continue;
                    };
                    let Some(Operation::Delete(count)) = changes.get(i + 1) else {
                        return true;
                    };
                    if !rest.is_empty() || self.rope.get_char(position + count - 1) != Some('\n') {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn apply_without_history(
        &mut self,
        id: Option<u64>,
        transaction: &Transaction,
        selection: Option<Selection>,
    ) {
        if self.readonly {
            return;
        }

        let previous_lines = self.line_count();
        let inserts_break = self.inserts_line_break(transaction);
        let old_rope = self.language.as_ref().map(|_| self.rope.clone());
        if !transaction.apply(&mut self.rope) {
            return;
        }

        let changes = transaction.changes();
        if !changes.is_empty() {
            self.version += 1;
            if inserts_break || self.line_count() != previous_lines {
                self.line_structure_version = self.version;
            }
            self.document_version += 1;

            Self::map_tracked_selections(&mut self.tracked, |selection| {
                selection.clone().map(changes)
            });

            let syntax_failed = self.syntax_error().is_some();
            for view in self.views.values_mut() {
                view.cancel_pending_input(self.rope.slice(..));
                view.inlay_hints.clear();
                view.take_jump();
                view.selection = view.selection.clone().map(changes);
                if let Some(excerpts) = &mut view.editable_excerpts {
                    excerpts.map(changes);
                }
                if syntax_failed {
                    view.highlights.clear();
                } else if let Some(old) = &old_rope {
                    view.highlights.map(old, changes);
                }
            }

            if let (Some(language), Some(old_rope)) = (&mut self.language, old_rope) {
                language.update(&old_rope, changes);
            }
        }

        if let Some(id) = id
            && let Some(selection) = selection.or_else(|| transaction.selection().cloned())
        {
            self.views.get_mut(&id).unwrap().selection = selection;
        }

        let slice = self.rope.slice(..);

        for view in self.views.values_mut() {
            if view.mode != TextMode::Insert {
                view.selection = view.selection.clone().ensure_invariants(slice);
            }
        }

        self.refresh_cursors();
    }

    fn replacement(&self, selection: Selection, values: &[String]) -> Transaction {
        let transaction = Transaction::change(
            &self.rope,
            selection.iter().enumerate().map(|(index, range)| {
                (
                    range.from(),
                    range.to(),
                    Some(values[index.min(values.len() - 1)].as_str().into()),
                )
            }),
        );
        let selection = selection.transform(|range| {
            Range::point(transaction.changes().map_pos(range.from(), Assoc::After))
        });
        transaction.with_selection(selection)
    }

    fn replace_selections(&mut self, id: u64, values: &[String]) -> Result<()> {
        let transaction = self.replacement(self.views[&id].selection.clone(), values);
        self.apply(id, transaction, None)
    }

    fn read_register(&self, id: u64, register: char) -> Option<Vec<String>> {
        if let Some((source, text)) = &self.clipboard_input
            && *source == register
        {
            return Some(vec![text.clone()]);
        }
        match register {
            '_' => Some(Vec::new()),
            '#' => Some(
                (1..=self.views[&id].selection.len())
                    .map(|i| i.to_string())
                    .collect(),
            ),
            '.' => Some(
                self.views[&id]
                    .selection
                    .fragments(self.rope.slice(..))
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            ),
            '%' => Some(vec![self.path.as_ref().map_or_else(
                || "[scratch]".into(),
                |path| path.display().to_string(),
            )]),
            _ => self
                .registers
                .values
                .lock()
                .unwrap()
                .get(&register)
                .cloned(),
        }
    }

    fn yank(&self, id: u64, register: char) -> Result<Option<String>> {
        let view = &self.views[&id];
        let values = view
            .selection
            .fragments(self.rope.slice(..))
            .map(std::borrow::Cow::into_owned)
            .collect::<Vec<_>>();

        self.write_register(register, values)
    }

    fn write_register(&self, register: char, values: Vec<String>) -> Result<Option<String>> {
        self.registers.write(register, values)
    }

    pub fn replace_line_range(
        &mut self,
        id: u64,
        lines: std::ops::Range<usize>,
        replacement: String,
    ) -> Result<TextEffect> {
        self.replace_line_ranges(id, std::iter::once((lines, replacement)))
    }

    pub fn replace_line_ranges(
        &mut self,
        id: u64,
        replacements: impl Iterator<Item = (std::ops::Range<usize>, String)>,
    ) -> Result<TextEffect> {
        anyhow::ensure!(!self.readonly, "buffer is read-only");
        self.ensure_view(id);
        let previous = self.version;
        let transaction = Transaction::change(
            &self.rope,
            replacements.map(|(lines, replacement)| {
                (
                    self.rope.line_to_char(lines.start),
                    self.rope.line_to_char(lines.end),
                    (!replacement.is_empty()).then_some(replacement.into()),
                )
            }),
        );
        self.apply_as_group(id, transaction)?;
        Ok(TextEffect {
            changed: self.version != previous,
            ..TextEffect::default()
        })
    }

    pub fn paste_text(&mut self, id: u64, text: &str) -> Result<TextEffect> {
        anyhow::ensure!(!self.readonly, "buffer is read-only");
        self.ensure_view(id);
        if text.is_empty() {
            return Ok(TextEffect::default());
        }
        let old_version = self.version;
        let text = text.to_owned();
        let values = std::slice::from_ref(&text);
        let insert = self.views[&id].mode == TextMode::Insert;
        let transaction = if insert {
            self.replacement(self.views[&id].selection.clone(), values)
        } else {
            self.paste_transaction(id, values, false)
        };
        self.apply_as_group(id, transaction)?;
        self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Follow;
        if insert
            && self.insert_playback == InsertPlayback::Idle
            && let InsertRecording::Recording(recording) =
                &mut self.views.get_mut(&id).unwrap().insert_recording
        {
            recording.events.push(InsertEvent::Paste(text));
        }
        Ok(TextEffect {
            changed: old_version != self.version,
            ..TextEffect::default()
        })
    }

    fn line_target(&self, command: TextCommand, row: usize) -> usize {
        let slice = self.rope.slice(..);
        match command {
            TextCommand::GotoLineStart => slice.line_to_char(row),
            TextCommand::GotoFirstNonwhitespace => {
                let start = slice.line_to_char(row);
                let offset = slice
                    .line(row)
                    .chars()
                    .take_while(|c| c.is_whitespace() && *c != '\n' && *c != '\r')
                    .count();

                start + offset
            }
            TextCommand::GotoLineEnd => {
                let end = self.line_end(row);
                if end > slice.line_to_char(row) {
                    prev_grapheme_boundary(slice, end)
                } else {
                    end
                }
            }
            _ => unreachable!("line targets only apply to line-local commands"),
        }
    }

    fn line_end(&self, row: usize) -> usize {
        let line = self.rope.line(row);

        self.rope.line_to_char(row)
            + line
                .to_string()
                .trim_end_matches(['\r', '\n'])
                .chars()
                .count()
    }

    fn repeat_insert(&mut self, id: u64, count: usize) -> Result<TextEffect> {
        anyhow::ensure!(
            self.insert_playback == InsertPlayback::Idle,
            "Cannot repeat insert recursively"
        );
        anyhow::ensure!(
            self.views[&id].mode != TextMode::Insert,
            "Finish the current insertion before repeating"
        );
        let Some(recording) = self.insert_history.0.lock().unwrap().clone() else {
            return Ok(TextEffect::default());
        };
        self.insert_playback = InsertPlayback::Replaying;
        let result = (|| {
            let mut effect = TextEffect::default();
            for _ in 0..count {
                let view = self.views.get_mut(&id).unwrap();
                view.count = recording.count.into();
                view.register = recording.register;
                let entry = self.execute(id, recording.command)?;
                effect.clipboard = entry.clipboard.or(effect.clipboard);
                effect.primary_clipboard = entry.primary_clipboard.or(effect.primary_clipboard);
                for event in &recording.events {
                    let step = match event {
                        InsertEvent::Command(command) => self.execute(id, *command)?,
                        InsertEvent::Input(input) => self.input_event(id, *input)?,
                        InsertEvent::Paste(text) => self.paste_text(id, text)?,
                    };
                    effect.clipboard = step.clipboard.or(effect.clipboard);
                    effect.primary_clipboard = step.primary_clipboard.or(effect.primary_clipboard);
                }
            }
            Ok(effect)
        })();
        self.insert_playback = InsertPlayback::Idle;
        result
    }

    fn join_lines(&mut self, id: u64, select_space: bool) -> Result<()> {
        let slice = self.rope.slice(..);
        let mut changes = Vec::new();
        for range in &self.views[&id].selection {
            let (first, mut last) = range.line_range(slice);
            if first == last {
                last = (last + 1).min(slice.len_lines() - 1);
            }
            let comment_token = |row| {
                let line = slice.line(row).to_string();
                let line = line.trim_start_matches([' ', '\t']);
                ["///", "//!", "//"]
                    .into_iter()
                    .find(|token| line.starts_with(token))
            };
            let mut token = self.is_rust().then(|| comment_token(first)).flatten();
            for row in first..last {
                let from = self.line_end(row);
                let mut to = slice.line_to_char(row + 1);
                while to < slice.len_chars() && matches!(slice.char(to), ' ' | '\t') {
                    to += 1;
                }
                if self.is_rust()
                    && let Some(next_token) = comment_token(row + 1)
                {
                    if token == Some(next_token) {
                        to += next_token.chars().count();
                        while to < slice.len_chars() && matches!(slice.char(to), ' ' | '\t') {
                            to += 1;
                        }
                    } else {
                        token = Some(next_token);
                    }
                }
                let separator = (to != self.line_end(row + 1)).then(|| " ".into());
                changes.push((from, to, separator));
            }
        }
        changes.sort_unstable_by_key(|(from, _, _)| *from);
        changes.dedup();
        if changes.is_empty() {
            return Ok(());
        }
        let transaction = Transaction::change(&self.rope, changes.iter().cloned());
        let selection = if select_space {
            let ranges = changes
                .iter()
                .filter(|(_, _, value)| value.is_some())
                .map(|(from, _, _)| {
                    let pos = transaction.changes().map_pos(*from, Assoc::Before);
                    Range::new(pos, pos + 1)
                })
                .collect::<SmallVec<_>>();
            (!ranges.is_empty()).then(|| Selection::new(ranges, 0))
        } else {
            None
        };
        self.apply(id, transaction, selection)
    }

    fn paste_transaction(&self, id: u64, values: &[String], before: bool) -> Transaction {
        let slice = self.rope.slice(..);
        let selection = &self.views[&id].selection;
        let linewise = values
            .iter()
            .any(|value| helix_core::line_ending::get_line_ending_of_str(value).is_some());
        let mut offset = 0;
        let mut ranges = SmallVec::new();
        let transaction = Transaction::change(
            &self.rope,
            selection.iter().enumerate().map(|(index, range)| {
                let pos = match (before, linewise) {
                    (true, true) => slice.line_to_char(slice.char_to_line(range.from())),
                    (false, true) => {
                        slice.line_to_char((range.line_range(slice).1 + 1).min(slice.len_lines()))
                    }
                    (true, false) => range.from(),
                    (false, false) => range.to(),
                };
                let value = &values[index.min(values.len() - 1)];
                let len = value.chars().count();
                ranges.push(
                    Range::new(pos + offset, pos + offset + len).with_direction(range.direction()),
                );
                offset += len;
                (pos, pos, Some(value.as_str().into()))
            }),
        );
        if self.views[&id].mode == TextMode::Normal {
            transaction.with_selection(Selection::new(ranges, selection.primary_index()))
        } else {
            transaction
        }
    }

    fn start_word_jump(&mut self, id: u64) {
        let slice = self.rope.slice(..);
        let view = &self.views[&id];
        let line_start = |line: usize| slice.line_to_char(line.min(slice.len_lines()));
        let ranges: Vec<_> = match &view.projection {
            Some(Projection::Lines(lines)) => lines
                .iter()
                .map(|lines| line_start(lines.start)..line_start(lines.end))
                .collect(),
            Some(Projection::WrappedRows(rows)) => rows
                .chunk_by(|a, b| a.end == b.start)
                .map(|run| {
                    run[0].start.min(slice.len_chars())
                        ..run[run.len() - 1].end.min(slice.len_chars())
                })
                .collect(),
            None => {
                let start = line_start(view.scroll);
                let end = line_start(view.scroll + view.viewport_height);
                let visible = if let Some(wrap::Viewport::Visible { chars, .. }) = &view.wrapped {
                    chars.start.clamp(start, end)..chars.end.clamp(start, end)
                } else {
                    start..end
                };
                Vec::from_iter(std::iter::once(visible))
            }
        };
        let ranges: Vec<_> = if let Some(excerpts) = &view.editable_excerpts {
            ranges
                .into_iter()
                .flat_map(|visible| {
                    excerpts.ranges().iter().filter_map(move |excerpt| {
                        let chars = visible.start.max(excerpt.start)..visible.end.min(excerpt.end);
                        (!chars.is_empty()).then_some(chars)
                    })
                })
                .collect()
        } else {
            ranges
        };
        let cursor = view.selection.primary().cursor(slice);
        let mut forward = ranges
            .iter()
            .filter(|chars| chars.end > cursor)
            .flat_map(|chars| jump_words(slice, chars.clone(), cursor, Direction::Forward));
        let mut backward = ranges
            .iter()
            .rev()
            .filter(|chars| chars.start < cursor)
            .flat_map(|chars| jump_words(slice, chars.clone(), cursor, Direction::Backward));

        // Keep Helix's alternating, nearest-word-first label order.
        let mut words = Vec::new();
        while words.len() < 26 * 26 {
            let next = forward.next();
            let previous = backward.next();
            if next.is_none() && previous.is_none() {
                break;
            }
            words.extend(
                [next, previous]
                    .into_iter()
                    .flatten()
                    .take(26 * 26 - words.len()),
            );
        }

        let view = self.views.get_mut(&id).unwrap();
        view.pending = if words.is_empty() {
            PendingInput::None
        } else {
            PendingInput::GotoWord { words, first: None }
        };
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The motion dispatch applies each command to the same selection while preserving its mode-specific extension and half-page scroll rules."
    )]
    fn move_selection(
        &mut self,
        id: u64,
        command: TextCommand,
        count: usize,
        source_distance: &dyn Fn(usize, usize) -> usize,
    ) {
        let slice = self.rope.slice(..);
        let extend = self.views[&id].mode == TextMode::Select;
        let insert = self.views[&id].mode == TextMode::Insert;
        let behaviour = if extend {
            Movement::Extend
        } else {
            Movement::Move
        };
        let page_scroll = match command {
            TextCommand::PageHalfDown => Some(zess_ui::HalfPageScroll::new(
                self.views[&id].viewport_height,
                count,
                zess_ui::ScrollDirection::Down,
            )),
            TextCommand::PageHalfUp => Some(zess_ui::HalfPageScroll::new(
                self.views[&id].viewport_height,
                count,
                zess_ui::ScrollDirection::Up,
            )),
            _ => None,
        };
        let vertical_count = page_scroll
            .as_ref()
            .map_or(count, zess_ui::HalfPageScroll::distance);
        let selection = self.views[&id].selection.clone().transform(|range| {
            let cursor = range.cursor(slice);
            let row = slice.char_to_line(cursor);
            let mut annotations = TextAnnotations::default();
            let format = TextFormat::default();
            let move_word = |motion: fn(RopeSlice<'_>, Range, usize) -> Range| {
                let moved = motion(slice, range, count);
                if extend {
                    Range::new(range.anchor, moved.head)
                } else {
                    moved
                }
            };
            let moved = match command {
                TextCommand::MoveLeft | TextCommand::MoveRight => {
                    let direction = if command == TextCommand::MoveLeft {
                        Direction::Backward
                    } else {
                        Direction::Forward
                    };
                    movement::move_horizontally(
                        slice,
                        range,
                        direction,
                        count,
                        behaviour,
                        &format,
                        &mut annotations,
                    )
                }
                TextCommand::MoveDown
                | TextCommand::PageHalfDown
                | TextCommand::MoveUp
                | TextCommand::PageHalfUp => {
                    let direction =
                        if matches!(command, TextCommand::MoveUp | TextCommand::PageHalfUp) {
                            Direction::Backward
                        } else {
                            Direction::Forward
                        };
                    movement::move_vertically(
                        slice,
                        range,
                        direction,
                        source_distance(row, vertical_count),
                        behaviour,
                        &format,
                        &mut annotations,
                    )
                }
                TextCommand::MoveWordStartForward => move_word(movement::move_next_word_start),
                TextCommand::MoveWordStartBackward => move_word(movement::move_prev_word_start),
                TextCommand::MoveWordEndForward => move_word(movement::move_next_word_end),
                TextCommand::MoveLongWordStartForward => {
                    move_word(movement::move_next_long_word_start)
                }
                TextCommand::MoveLongWordStartBackward => {
                    move_word(movement::move_prev_long_word_start)
                }
                TextCommand::MoveLongWordEndForward => move_word(movement::move_next_long_word_end),
                TextCommand::GotoNextParagraph => {
                    movement::move_next_paragraph(slice, range, count, behaviour)
                }
                TextCommand::GotoPreviousParagraph => {
                    movement::move_prev_paragraph(slice, range, count, behaviour)
                }
                TextCommand::GotoLineStart
                | TextCommand::GotoFirstNonwhitespace
                | TextCommand::GotoLineEnd => {
                    range.put_cursor(slice, self.line_target(command, row), extend)
                }
                _ => range,
            };

            if insert {
                Range::point(moved.cursor(slice))
            } else {
                moved
            }
        });

        let view = self.views.get_mut(&id).unwrap();
        view.selection = if insert {
            selection
        } else {
            selection.ensure_invariants(slice)
        };
        if let Some(page_scroll) = page_scroll {
            let row = slice.char_to_line(view.selection.primary().cursor(slice));
            view.scroll = page_scroll.viewport_start(view.scroll, row, 5);
        }
    }

    fn select_lines(&mut self, id: u64, count: usize, bounds_only: bool) {
        let slice = self.rope.slice(..);
        let selection = self.views[&id].selection.clone().transform(|range| {
            let (first, last) = range.line_range(slice);
            let from = slice.line_to_char(first);
            let end = if last + 1 == slice.len_lines() {
                slice.len_chars()
            } else {
                slice.line_to_char(last + 1)
            };
            let additional = if bounds_only {
                1
            } else {
                count + usize::from(range.from() == from && range.to() == end)
            };
            let to_line = (last + additional).min(slice.len_lines());
            let to = if to_line == slice.len_lines() {
                slice.len_chars()
            } else {
                slice.line_to_char(to_line)
            };

            if bounds_only {
                Range::new(from, to).with_direction(range.direction())
            } else {
                Range::new(from, to)
            }
        });

        self.views.get_mut(&id).unwrap().selection = selection.ensure_invariants(slice);
    }

    fn open_lines(&mut self, id: u64, above: bool, count: usize) -> Result<()> {
        let line_ending = self.line_ending.as_str();
        let selection = self.views[&id].selection.clone();
        let mut changes = Vec::new();
        let mut positions = Vec::new();

        for range in &selection {
            let row = self.rope.char_to_line(range.cursor(self.rope.slice(..)));
            let pos = if above {
                self.rope.line_to_char(row)
            } else {
                self.line_end(row)
            };
            let indentation = if above {
                self.line_indentation(self.line_end(row))
            } else {
                self.newline_indentation(pos)
            };
            let text = if above {
                format!("{indentation}{line_ending}").repeat(count)
            } else {
                format!("{line_ending}{indentation}").repeat(count)
            };

            positions.push((pos, indentation.chars().count()));
            changes.push((pos, pos, Some(text.into())));
        }

        let transaction = Transaction::change(&self.rope, changes.into_iter());
        let selection = Selection::new(
            positions
                .into_iter()
                .map(|(pos, indentation)| {
                    Range::point(if above {
                        transaction.changes().map_pos(pos, Assoc::Before) + indentation
                    } else {
                        transaction.changes().map_pos(pos, Assoc::After)
                    })
                })
                .collect(),
            selection.primary_index(),
        );

        self.apply_with(id, transaction, Some(selection), |buffer| {
            buffer.views.get_mut(&id).unwrap().mode = TextMode::Insert;
            Ok(())
        })
    }

    fn detect_language(&self, path: &Path) -> Option<LanguageAttachment> {
        self.syntax_provider
            .language_for_path(path)
            .map(|language| LanguageAttachment::new(language, self.syntax_provider.clone()))
    }

    pub fn language_id(&self) -> Option<&str> {
        self.language.as_ref().map(LanguageAttachment::id)
    }

    pub fn has_outline(&self) -> bool {
        self.language
            .as_ref()
            .is_some_and(LanguageAttachment::has_outline)
    }

    /// Selects a configured language, or disables language features for plain text.
    pub fn set_language(&mut self, id: Option<&str>) -> Result<()> {
        let language = id
            .map(|id| {
                self.syntax_provider
                    .language_for_name(id)
                    .map(|language| LanguageAttachment::new(language, self.syntax_provider.clone()))
                    .with_context(|| format!("unknown language {id:?}"))
            })
            .transpose()?;
        self.language = language;
        self.language_detection = LanguageDetection::Explicit;
        self.invalidate_language_layout();
        Ok(())
    }

    fn invalidate_language_layout(&mut self) {
        for view in self.views.values_mut() {
            view.highlights.clear();
        }
    }

    pub fn syntax_error(&self) -> Option<&zess_error::SharedError> {
        self.language.as_ref().and_then(LanguageAttachment::error)
    }

    fn is_rust(&self) -> bool {
        self.language_id() == Some("rust")
    }

    pub fn indentation(&self) -> (helix_core::indent::IndentStyle, usize) {
        self.language
            .as_ref()
            .and_then(LanguageAttachment::indentation)
            .unwrap_or((helix_core::indent::IndentStyle::Spaces(4), 4))
    }

    fn line_indentation(&self, pos: usize) -> String {
        let start = self.rope.line_to_char(self.rope.char_to_line(pos));

        self.rope
            .slice(start..pos)
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .collect()
    }

    fn newline_indentation(&mut self, pos: usize) -> String {
        let mut indentation = self.line_indentation(pos);
        let indent_style = self.indentation().0;

        if self.is_rust() {
            let line = self.rope.char_to_line(pos);
            let start = self.rope.line_to_char(line);
            let prefix = self.rope.slice(start..pos).to_string();
            let prefix = prefix.trim_end();
            if prefix.ends_with('{') {
                let byte = self.rope.line_to_byte(line) + prefix.len() - 1;
                let syntax = self
                    .language
                    .as_mut()
                    .and_then(|language| language.syntax_for_command(&self.rope));
                let opener = syntax.and_then(|syntax| {
                    let start = u32::try_from(byte).ok()?;
                    let end = u32::try_from(byte + 1).ok()?;
                    syntax.descendant_for_byte_range(start, end)
                });

                if opener.is_some_and(|node| node.kind() == "{") {
                    indentation.push_str(indent_style.as_str());
                }
            }
        }

        indentation
    }

    fn insert_closing_brace(&mut self, id: u64) -> Result<()> {
        let slice = self.rope.slice(..);
        let language = &mut self.language;
        let selection = self.views[&id].selection.clone().transform(|range| {
            let start = slice.line_to_char(slice.char_to_line(range.head));
            let prefix = slice.slice(start..range.head).to_string();
            let indentation_may_change_selection = !prefix.is_empty() || !range.is_empty();
            if !indentation_may_change_selection
                || !prefix.chars().all(|ch| ch == ' ' || ch == '\t')
            {
                return range;
            }

            let trailing_whitespace = slice
                .chars_at(range.head)
                .reversed()
                .take_while(|ch| ch.is_whitespace())
                .count();
            let byte = slice
                .char_to_byte(range.head - trailing_whitespace)
                .saturating_sub(1);
            let syntax = language
                .as_mut()
                .and_then(|language| language.syntax_for_command(&self.rope));
            let mut node = syntax.and_then(|syntax| {
                let start = u32::try_from(byte).ok()?;
                let end = u32::try_from((byte + 1).min(slice.len_bytes())).ok()?;
                syntax.descendant_for_byte_range(start, end)
            });
            let code_boundary = node
                .as_ref()
                .is_some_and(|node| matches!(node.kind(), "{" | "}" | ";" | ")" | "]"));

            while let Some(current) = node {
                if current.kind() == "ERROR" && !code_boundary {
                    return range;
                }

                if matches!(
                    current.kind(),
                    "string_literal"
                        | "raw_string_literal"
                        | "char_literal"
                        | "line_comment"
                        | "block_comment"
                ) {
                    return range;
                }

                node = current.parent();
            }

            let removed = if prefix.ends_with('\t') {
                1
            } else {
                prefix
                    .chars()
                    .rev()
                    .take_while(|ch| *ch == ' ')
                    .take(4)
                    .count()
            };

            Range::new(range.head - removed, range.head)
        });

        let transaction = self.replacement(selection, &["}".into()]);
        self.apply(id, transaction, None)
    }

    fn find_character(
        &mut self,
        id: u64,
        direction: Direction,
        till: bool,
        target: char,
        count: usize,
    ) {
        let slice = self.rope.slice(..);
        let forward = direction == Direction::Forward;
        let extend = self.views[&id].mode == TextMode::Select;
        let selection = self.views[&id].selection.clone().transform(|range| {
            let start = range.cursor(slice);
            let found = if forward {
                slice
                    .chars_at((start + 1).min(slice.len_chars()))
                    .enumerate()
                    .filter(|(_, ch)| *ch == target)
                    .nth(count - 1)
                    .map(|(offset, _)| start + offset + 1)
            } else {
                let mut chars = slice.chars_at(start);

                chars.reverse();
                chars
                    .enumerate()
                    .filter(|(_, ch)| *ch == target)
                    .nth(count - 1)
                    .map(|(offset, _)| start - offset - 1)
            };

            let Some(mut pos) = found else {
                return range;
            };
            if till {
                pos = if forward {
                    prev_grapheme_boundary(slice, pos)
                } else {
                    next_grapheme_boundary(slice, pos)
                };
            }

            range.put_cursor(slice, pos, extend)
        });

        self.views.get_mut(&id).unwrap().selection = selection.ensure_invariants(slice);
    }

    fn build_regex(&self, pattern: &str) -> Result<helix_stdx::rope::Regex> {
        helix_stdx::rope::RegexBuilder::new()
            .syntax(
                helix_stdx::rope::Config::new()
                    .case_insensitive(!pattern.chars().any(char::is_uppercase))
                    .multi_line(true)
                    .crlf(self.line_ending == LineEnding::Crlf),
            )
            .build(pattern)
            .context("invalid regular expression")
    }

    fn regex_selection(
        &mut self,
        id: u64,
        operation: TextPromptKind,
        regex: &helix_stdx::rope::Regex,
        movement: Movement,
    ) -> Result<()> {
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        view.check_visible_selection(slice)?;
        if matches!(operation, TextPromptKind::Select | TextPromptKind::Split) {
            let selection = if operation == TextPromptKind::Select {
                helix_core::selection::select_on_matches(slice, &view.selection, regex)
                    .context("nothing selected")?
            } else {
                helix_core::selection::split_on_matches(slice, &view.selection, regex)
            };
            view.selection = selection.ensure_invariants(slice);
            view.scroll_intent = ScrollIntent::Follow;
            return Ok(());
        }

        let primary = view.selection.primary();
        let start = if operation == TextPromptKind::SearchBackward {
            helix_core::graphemes::ensure_grapheme_boundary_prev(slice, primary.from())
        } else {
            helix_core::graphemes::ensure_grapheme_boundary_next(slice, primary.to())
        };
        let start = slice.char_to_byte(start);
        let found = if let Some(excerpts) = &view.editable_excerpts {
            let backward = operation == TextPromptKind::SearchBackward;
            let search = |bounds: ops::Range<usize>| {
                let mut ranges = excerpts.ranges().iter().filter_map(|range| {
                    let from = slice.char_to_byte(range.start).max(bounds.start);
                    let to = slice.char_to_byte(range.end).min(bounds.end);
                    (from <= to).then_some(from..to)
                });
                if backward {
                    ranges
                        .rev()
                        .find_map(|range| regex.find_iter(slice.regex_input_at_bytes(range)).last())
                } else {
                    ranges.find_map(|range| regex.find(slice.regex_input_at_bytes(range)))
                }
            };
            if backward {
                search(0..start).or_else(|| search(start..slice.len_bytes()))
            } else {
                search(start..slice.len_bytes()).or_else(|| search(0..slice.len_bytes()))
            }
        } else if operation == TextPromptKind::SearchBackward {
            regex
                .find_iter(slice.regex_input_at_bytes(..start))
                .last()
                .or_else(|| regex.find_iter(slice.regex_input_at_bytes(start..)).last())
        } else {
            regex
                .find(slice.regex_input_at_bytes(start..))
                .or_else(|| regex.find(slice.regex_input()))
        };

        if let Some(found) = found
            && found.end() != 0
        {
            let range = Range::new(
                slice.byte_to_char(found.start()),
                slice.byte_to_char(found.end()),
            )
            .with_direction(primary.direction());
            let selection = match movement {
                Movement::Extend => view.selection.clone().push(range),
                Movement::Move => view
                    .selection
                    .clone()
                    .replace(view.selection.primary_index(), range),
            }
            .ensure_invariants(slice);
            view.select_if_changed(selection, ScrollIntent::Follow);
        }
        Ok(())
    }

    pub fn outline(&mut self) -> Vec<OutlineSymbol> {
        self.language
            .as_mut()
            .map_or_else(Vec::new, |language| language.outline(&self.rope))
    }

    /// Requests syntax for a background outline refresh and reports whether it can proceed.
    pub fn poll_outline_syntax(&mut self) -> bool {
        self.language.as_mut().is_none_or(|language| {
            language.request();
            language.finished()
        })
    }

    pub fn jump_to_position(&mut self, id: u64, position: usize) {
        self.select_position(id, position, false, ScrollIntent::Jump);
    }

    /// Move or extend the primary Helix selection to a rendered character position.
    pub fn select_at(&mut self, id: u64, position: usize, extend: bool) {
        self.select_position(id, position, extend, ScrollIntent::Follow);
    }

    fn select_position(&mut self, id: u64, position: usize, extend: bool, intent: ScrollIntent) {
        self.ensure_view(id);
        self.commit_group();
        self.cancel_pending_command(id);
        let slice = self.rope.slice(..);
        let position = position.min(slice.len_chars());
        let view = self.views.get_mut(&id).unwrap();
        let selection = if extend {
            let range = view.selection.primary().put_cursor(slice, position, true);
            Selection::single(range.anchor, range.head)
        } else {
            Selection::point(position)
        };
        let selection = if view.mode == TextMode::Insert && !extend {
            selection
        } else {
            selection.ensure_invariants(slice)
        };
        if !view.selection_is_visible(slice, &selection) {
            return;
        }
        view.selection = selection;
        view.scroll_intent = intent;
        self.refresh_cursors();
    }

    /// Sets the first source line for the next layout, preserving the selection and scroll mode.
    pub fn set_view_top_line(&mut self, id: u64, line: usize) {
        self.ensure_view(id);
        let view = self.views.get_mut(&id).unwrap();
        view.scroll = line.min(self.rope.len_lines().saturating_sub(1));
    }

    /// Keeps the requested first line instead of following the selection on the next layout.
    pub fn scroll_view_to_line(&mut self, id: u64, line: usize) {
        self.set_view_top_line(id, line);
        self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Manual;
    }

    pub fn set_scroll_mode(&mut self, id: u64, mode: ScrollMode) {
        self.ensure_view(id);
        self.views.get_mut(&id).unwrap().scroll_intent = mode.into();
    }

    pub fn scroll_view(&mut self, id: u64, horizontal: isize, vertical: isize) {
        self.ensure_view(id);
        let view = &self.views[&id];
        if let Some(wrap::Viewport::Visible {
            indicator_width, ..
        }) = view.wrapped
        {
            if vertical != 0 {
                let (width, height) = (view.viewport_width, view.viewport_height);
                self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Manual;
                self.layout_wrapped_view(id, width, height, vertical, indicator_width);
            }
            return;
        }
        let line_count = self.rope.len_lines();
        let maximum_column = if horizontal == 0 {
            None
        } else {
            Some(self.maximum_view_width(id, view.viewport_width))
        };

        let view = self.views.get_mut(&id).unwrap();
        view.scroll =
            zess_ui::scroll_by_rows(view.scroll, vertical, line_count, view.viewport_height);

        if let Some(maximum_column) = maximum_column {
            view.horizontal_scroll = view
                .horizontal_scroll
                .saturating_add_signed(horizontal)
                .min(maximum_column.saturating_sub(view.viewport_width));
        }

        view.scroll_intent = ScrollIntent::Manual;
    }

    /// Projected rows use source columns without inlay hints. Keep following
    /// the cursor if the requested scroll cannot move the viewport.
    pub fn scroll_projected_columns(&mut self, id: u64, delta: isize) -> bool {
        let maximum = self.maximum_line_width();
        let Some(view) = self.views.get_mut(&id) else {
            return false;
        };
        let next = view
            .horizontal_scroll
            .saturating_add_signed(delta)
            .min(maximum.saturating_sub(view.viewport_width));
        if next == view.horizontal_scroll {
            return false;
        }
        view.horizontal_scroll = next;
        view.scroll_intent = ScrollIntent::Manual;
        true
    }

    fn maximum_view_width(&mut self, id: u64, width: usize) -> usize {
        let mut maximum = self.maximum_line_width();
        let hints = &self.views[&id].inlay_hints;
        let display = DisplayLayout {
            width,
            tab_width: self.tab_width(),
            hints,
            indicator_width: None,
        };
        let mut remaining = hints.as_slice();
        while let Some(hint) = remaining.first() {
            let line = self.rope.char_to_line(hint.position);
            let start = self.rope.line_to_char(line);
            let text = self.rope.line(line);
            let last = display
                .cells(text, start, false)
                .find(|cell| cell.line_end)
                .expect("each line should end with a newline or EOF cell");
            maximum = maximum.max(last.line_width());
            remaining =
                &remaining[remaining.partition_point(|hint| hint.position <= last.position)..];
        }
        maximum
    }

    fn maximum_line_width(&mut self) -> usize {
        let tab_width = self.indentation().1;
        if let Some((version, tabs, width)) = self.line_width
            && version == self.version
            && tabs == tab_width
        {
            return width;
        }
        let display = DisplayLayout {
            width: 0,
            tab_width,
            hints: &[],
            indicator_width: None,
        };
        let width = display
            .cells(self.rope.slice(..), 0, false)
            .filter(|cell| cell.line_end)
            .map(|cell| cell.column)
            .max()
            .unwrap_or(0);
        self.line_width = Some((self.version, tab_width, width));
        width
    }

    fn layout_unwrapped_preview(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
    ) {
        if viewport.horizontal_scroll > 0 {
            viewport.horizontal_scroll = viewport
                .horizontal_scroll
                .min(self.maximum_line_width().saturating_sub(width));
        }
        viewport.width = width;
        viewport.height = height;
        viewport.scroll = viewport
            .scroll
            .min(self.line_count().saturating_sub(height.max(1)));
    }

    /// Renders text without allocating editing state.
    pub fn render_preview(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
        soft_wrap: bool,
    ) -> Vec<FrameRow> {
        viewport.hit_positions.clear();
        if soft_wrap && width > 0 {
            return self.render_wrapped_preview(viewport, width, height);
        }
        self.layout_unwrapped_preview(viewport, width, height);
        let tab_width = self.indentation().1;
        let (rows, hit_positions) = paint_text(
            &self.rope,
            &mut self.language,
            None,
            self.readonly,
            TextPaint {
                display: DisplayLayout {
                    hints: &[],
                    width,
                    tab_width,
                    indicator_width: None,
                },
                wrapped_rows: None,
                viewport: PreviewViewport {
                    scroll: viewport.scroll,
                    horizontal_scroll: viewport.horizontal_scroll,
                    width,
                    height,
                    ..PreviewViewport::default()
                },
                selection: None,
                projected_selection: None,
                focused: false,
                jump_labels: &HashMap::new(),
            },
        );
        viewport.hit_positions = hit_positions;
        rows
    }

    fn layout_wrapped_preview(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
    ) -> Option<std::ops::Range<usize>> {
        let tab_width = self.indentation().1;
        let format = TextFormat {
            tab_width: u16::try_from(tab_width).unwrap_or(u16::MAX),
            ..TextFormat::default()
        };
        let slice = self.rope.slice(..);
        let annotations = TextAnnotations::default();
        if self.preview_wrap.as_ref().is_none_or(|layout| {
            layout.version != self.version || layout.width != width || layout.tabs != tab_width
        }) {
            self.preview_wrap = Some(PreviewWrap {
                version: self.version,
                width,
                tabs: tab_width,
                rows: Vec::new(),
                complete: false,
            });
        }
        let layout = self.preview_wrap.as_mut().unwrap();
        let requested = viewport
            .scroll
            .saturating_add(height.max(1))
            .saturating_add(1);
        if !layout.complete && layout.rows.len() < requested {
            let start = layout.rows.last().copied().unwrap_or(0);
            let base = layout.rows.len().saturating_sub(1);
            let mut formatter = wrap_preview_graphemes(
                DocumentFormatter::new_at_prev_checkpoint(
                    slice.slice(start..),
                    &format,
                    &annotations,
                    0,
                ),
                width,
                format.tab_width,
            );
            loop {
                let Some(grapheme) = formatter.next() else {
                    layout.complete = true;
                    break;
                };
                if base + grapheme.visual_pos.row == layout.rows.len() {
                    layout.rows.push(start + grapheme.char_idx);
                }
                if grapheme.source.is_eof() {
                    layout.complete = true;
                    break;
                }
                if layout.rows.len() >= requested {
                    break;
                }
            }
        }
        viewport.width = width;
        viewport.height = height;
        viewport.horizontal_scroll = 0;
        if layout.complete {
            viewport.scroll = viewport
                .scroll
                .min(layout.rows.len().saturating_sub(height.max(1)));
        }
        let &start_char = layout.rows.get(viewport.scroll)?;
        let end_char = layout
            .rows
            .get(viewport.scroll.saturating_add(height))
            .copied()
            .unwrap_or_else(|| slice.len_chars());
        Some(start_char..end_char)
    }

    pub fn layout_preview(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
        soft_wrap: bool,
    ) {
        if soft_wrap && width > 0 {
            self.layout_wrapped_preview(viewport, width, height);
        } else {
            self.layout_unwrapped_preview(viewport, width, height);
        }
    }

    fn render_wrapped_preview(
        &mut self,
        viewport: &mut PreviewViewport,
        width: usize,
        height: usize,
    ) -> Vec<FrameRow> {
        let Some(range) = self.layout_wrapped_preview(viewport, width, height) else {
            return Vec::new();
        };
        let start_char = range.start;
        let end_char = range.end;
        let slice = self.rope.slice(..);
        let format = TextFormat {
            tab_width: u16::try_from(self.tab_width()).unwrap_or(u16::MAX),
            ..TextFormat::default()
        };
        let annotations = TextAnnotations::default();
        let start_byte = slice.char_to_byte(start_char);
        let end_byte = slice.char_to_byte(end_char);
        let highlights = self.language.as_mut().map_or_else(Vec::new, |language| {
            language.highlights(&self.rope, start_byte..end_byte)
        });
        let scopes = self.language.as_ref().map(LanguageAttachment::scopes);
        let mut syntax_styles = SyntaxStyles {
            ranges: &highlights,
            scopes: scopes.as_deref().map_or(&[], Vec::as_slice),
        };
        let mut rows = Vec::<FrameRow>::new();
        for grapheme in wrap_preview_graphemes(
            DocumentFormatter::new_at_prev_checkpoint(
                slice.slice(start_char..),
                &format,
                &annotations,
                0,
            ),
            width,
            format.tab_width,
        ) {
            let row = grapheme.visual_pos.row;
            if row >= height {
                break;
            }
            rows.resize_with(row + 1, FrameRow::default);
            let source = start_char + grapheme.char_idx;
            viewport
                .hit_positions
                .resize_with(row + 1, || vec![source; width]);
            if grapheme.source.is_eof() || matches!(grapheme.raw, Grapheme::Newline) {
                let first = grapheme.visual_pos.col.min(width);
                viewport.hit_positions[row][first..].fill(source);
                continue;
            }
            let first = grapheme.visual_pos.col.min(width);
            let end = first.saturating_add(grapheme.width()).min(width);
            viewport.hit_positions[row][first..end].fill(source);
            viewport.hit_positions[row][end..].fill(source + grapheme.doc_chars());
            let position = slice.char_to_byte(start_char + grapheme.char_idx);
            let style = syntax_styles.style_at(position);
            let used = rows[row]
                .spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.text.as_str()))
                .sum::<usize>();
            if grapheme.visual_pos.col > used {
                rows[row].spans.push(Span {
                    base_style: None,
                    text: " ".repeat(grapheme.visual_pos.col - used),
                    style: String::new(),
                });
            }
            let value = if grapheme.width() > width {
                " ".repeat(width)
            } else {
                grapheme.raw.to_string()
            };
            let text = value.chars().map(printable_character).collect::<String>();
            if let Some(last) = rows[row]
                .spans
                .last_mut()
                .filter(|span| span.style == style)
            {
                last.text.push_str(&text);
            } else {
                rows[row].spans.push(Span {
                    base_style: None,
                    text,
                    style: style.into(),
                });
            }
        }
        rows
    }

    pub fn layout_text_view(&mut self, id: u64, width: usize, height: usize) -> (usize, usize) {
        self.layout_unwrapped_view(id, width, height, false)
    }

    fn layout_unwrapped_view(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        projected: bool,
    ) -> (usize, usize) {
        self.ensure_view(id);
        self.refresh_cursors();
        let tab_width = self.indentation().1;

        let view = &self.views[&id];
        let hints_version = if projected || view.inlay_hints.is_empty() {
            None
        } else {
            Some(view.hints_version)
        };
        let layout = HorizontalLayout {
            version: self.version,
            tab_width,
            width,
            hints_version,
        };
        let follow = view.scroll_mode() == ScrollMode::FollowSelection;
        let maximum_column =
            if !follow && view.horizontal_scroll > 0 && view.horizontal_layout != Some(layout) {
                Some(if projected {
                    self.maximum_line_width()
                } else {
                    self.maximum_view_width(id, width)
                })
            } else {
                None
            };
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        let (row, _) = view.cursor;
        if !projected && width != 0 && height != 0 && view.take_jump() {
            view.scroll = row.saturating_sub(zess_ui::jump_cursor_offset(height, 1, 0));
        } else if follow {
            view.scroll = zess_ui::scroll_with_margin(view.scroll, row, height, 0);
        } else {
            let mut limit = slice.len_lines().saturating_sub(height.max(1));
            if view.wrapped.is_none()
                && view.viewport_height == height
                && view.visible_lines.end == slice.len_lines()
            {
                limit = limit.max(view.visible_lines.start);
            }
            view.scroll = view.scroll.min(limit);
        }
        view.wrapped = None;
        view.horizontal_layout = Some(layout);
        view.viewport_width = width;
        view.viewport_height = height;
        view.visible_lines = if projected || width == 0 {
            0..0
        } else {
            view.scroll..(view.scroll + height).min(slice.len_lines())
        };

        let cursor_char = view.cursor_char(slice);
        let display = DisplayLayout {
            width,
            tab_width,
            hints: if projected { &[] } else { &view.inlay_hints },
            indicator_width: None,
        };
        let line_start = slice.line_to_char(row);
        let mut cells = display.cells(slice.line(row), line_start, false);
        let cursor = cells
            .find(|cell| cell.position >= cursor_char)
            .expect("the cursor should fall within the line or its EOF cell");
        let cursor_column = cursor.column;
        let cursor_end = cursor_column + cursor.cursor_width(width);
        if let Some(maximum) = maximum_column {
            // A cursor at a newline or EOF can occupy one cell beyond the text.
            view.horizontal_scroll = view
                .horizontal_scroll
                .min(maximum.max(cursor_end).saturating_sub(width));
        }

        if follow
            && view.horizontal_scroll > 0
            && let Some(end) = std::iter::once(cursor)
                .chain(cells)
                .take_while(|cell| cell.column < view.horizontal_scroll + width)
                .find(|cell| cell.line_end)
        {
            view.horizontal_scroll = view
                .horizontal_scroll
                .min(end.line_width().max(cursor_end).saturating_sub(width));
        }

        if follow && cursor_column < view.horizontal_scroll {
            view.horizontal_scroll = cursor_column;
        } else if follow && cursor_end > view.horizontal_scroll + width.max(1) {
            view.horizontal_scroll = cursor_end - width.max(1);
        }

        (row, cursor_column)
    }

    fn render_view(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        projected: Option<Vec<ops::Range<usize>>>,
        focused: bool,
        selection_override: Option<&[ops::Range<usize>]>,
    ) -> RenderResult {
        let (row, cursor_column) =
            self.layout_unwrapped_view(id, width, height, projected.is_some());
        let tab_width = self.tab_width();
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        let scroll = view.scroll.min(slice.len_lines());
        let default_lines = scroll..(scroll + height).min(slice.len_lines());
        let lines = projected
            .as_deref()
            .unwrap_or_else(|| std::slice::from_ref(&default_lines));
        let scroll = lines.first().map_or(0, |lines| lines.start);

        let jump_labels = view.jump_labels(slice);
        let mut rows = Vec::new();
        let mut hit_positions = Vec::new();
        let mut cursor = None;
        view.highlights.begin_frame(self.language.as_ref());
        for lines in lines {
            if (focused || view.jump_pending())
                && lines.contains(&row)
                && cursor_column >= view.horizontal_scroll
                && cursor_column < view.horizontal_scroll + width
            {
                let row_offset = row - lines.start;
                cursor = u16::try_from(cursor_column - view.horizontal_scroll)
                    .ok()
                    .zip(u16::try_from(rows.len() + row_offset).ok());
            }

            let (painted, hits) = paint_text(
                &self.rope,
                &mut self.language,
                Some(&mut view.highlights),
                self.readonly,
                TextPaint {
                    display: DisplayLayout {
                        hints: if projected.is_some() {
                            &[]
                        } else {
                            &view.inlay_hints
                        },
                        width,
                        tab_width,
                        indicator_width: None,
                    },
                    wrapped_rows: None,
                    viewport: PreviewViewport {
                        scroll: lines.start,
                        horizontal_scroll: view.horizontal_scroll,
                        width,
                        height: lines.len(),
                        ..PreviewViewport::default()
                    },
                    selection: selection_override.is_none().then_some(&view.selection),
                    projected_selection: selection_override,
                    focused,
                    jump_labels: &jump_labels,
                },
            );
            if rows.is_empty() {
                rows = painted;
                hit_positions = hits;
            } else {
                rows.extend(painted);
                hit_positions.extend(hits);
            }
        }

        let source_lines = lines.iter().cloned().flatten().map(Some).collect();
        view.projection = projected.map(Projection::Lines);
        RenderResult {
            hit_positions,
            source_lines,
            rows,
            cursor: view.rendered_cursor(cursor, focused),
            scroll,
        }
    }

    /// Paints a source range chosen by a view that combines rows from other buffers.
    pub fn render_at(
        &mut self,
        id: u64,
        width: usize,
        height: usize,
        first_line: usize,
        focused: bool,
    ) -> RenderResult {
        let count = self.rope.len_lines();
        self.render_view(
            id,
            width,
            height,
            Some(Vec::from_iter(std::iter::once(
                first_line.min(count)..(first_line + height).min(count),
            ))),
            focused,
            None,
        )
    }

    /// Paints ordered, disjoint source line ranges. Rows, hits and cursor are
    /// indexed across the concatenated ranges.
    /// A selection override supplies ordered, disjoint character ranges.
    pub fn render_projected(
        &mut self,
        id: u64,
        width: usize,
        mut lines: Vec<ops::Range<usize>>,
        focused: bool,
        selection_override: Option<&[ops::Range<usize>]>,
    ) -> RenderResult {
        let count = self.rope.len_lines();
        for range in &mut lines {
            range.start = range.start.min(count);
            range.end = range.end.min(count);
        }
        let height = lines.iter().map(ops::Range::len).sum();
        self.render_view(id, width, height, Some(lines), focused, selection_override)
    }

    pub fn render(&mut self, id: u64, width: usize, height: usize, focused: bool) -> RenderResult {
        self.render_view(id, width, height, None, focused, None)
    }
}

#[derive(Default)]
pub struct PreviewViewport {
    pub scroll: usize,
    pub horizontal_scroll: usize,
    pub width: usize,
    pub height: usize,
    pub hit_positions: Vec<Vec<usize>>,
}

struct PreviewWrap {
    version: u64,
    width: usize,
    tabs: usize,
    rows: Vec<usize>,
    complete: bool,
}

fn wrap_preview_graphemes(
    formatter: DocumentFormatter<'_>,
    width: usize,
    tab_width: u16,
) -> impl Iterator<Item = FormattedGrapheme<'_>> {
    formatter.scan((0, 0), move |(row, column), mut grapheme| {
        grapheme.raw.change_position(*column, tab_width);
        let newline = matches!(grapheme.raw, Grapheme::Newline);
        if !newline
            && !grapheme.source.is_eof()
            && *column > 0
            && *column + grapheme.width() > width
        {
            *row += 1;
            *column = 0;
            grapheme.raw.change_position(0, tab_width);
        }
        grapheme.visual_pos = helix_core::Position::new(*row, *column);
        if newline {
            *row += 1;
            *column = 0;
        } else if !grapheme.source.is_eof() {
            *column += grapheme.width();
        }
        Some(grapheme)
    })
}

const fn printable_character(ch: char) -> char {
    match ch {
        '\0'..='\u{1f}' => char::from_u32(0x2400 + ch as u32).unwrap(),
        '\u{7f}' => '\u{2421}',
        ch if ch.is_control() => '\u{fffd}',
        ch => ch,
    }
}

/// Resolves syntax styles as a renderer advances through document byte offsets.
struct SyntaxStyles<'a> {
    ranges: &'a [(ops::Range<usize>, usize)],
    scopes: &'a [String],
}

impl<'a> SyntaxStyles<'a> {
    fn style_at(&mut self, byte: usize) -> &'a str {
        while let Some(((range, scope), rest)) = self.ranges.split_first() {
            if range.end > byte {
                return if range.contains(&byte) {
                    self.scopes.get(*scope).map_or("", String::as_str)
                } else {
                    ""
                };
            }
            self.ranges = rest;
        }
        ""
    }
}

struct WrappedRows<'a> {
    ranges: &'a [ops::Range<usize>],
    source_lines: &'a [Option<usize>],
    indicator: &'a str,
    indicator_width: usize,
}

struct TextPaint<'a> {
    display: DisplayLayout<'a>,
    wrapped_rows: Option<WrappedRows<'a>>,
    viewport: PreviewViewport,
    selection: Option<&'a Selection>,
    projected_selection: Option<&'a [ops::Range<usize>]>,
    focused: bool,
    jump_labels: &'a HashMap<usize, char>,
}

#[expect(
    clippy::too_many_lines,
    reason = "The grapheme loop uses the same byte, character, and column offsets for syntax, selection, jump labels, and pointer hits."
)]
fn paint_text(
    rope: &Rope,
    language: &mut Option<LanguageAttachment>,
    visible: Option<&mut VisibleHighlights>,
    readonly: bool,
    TextPaint {
        display,
        wrapped_rows: wrapped,
        viewport,
        selection,
        projected_selection,
        focused,
        jump_labels,
    }: TextPaint<'_>,
) -> (Vec<FrameRow>, Vec<Vec<usize>>) {
    let width = viewport.width;
    let height = viewport.height;
    let slice = rope.slice(..);
    let lines = viewport.scroll..(viewport.scroll + height).min(slice.len_lines());
    let wrapped_rows = wrapped.as_ref().map(|rows| rows.ranges);
    let start_char = wrapped_rows
        .and_then(|rows| rows.first())
        .map_or_else(|| slice.line_to_char(lines.start), |row| row.start);
    let end_char = wrapped_rows
        .and_then(|rows| rows.last())
        .map_or_else(|| slice.line_to_char(lines.end), |row| row.end);
    let start_byte = slice.char_to_byte(start_char);
    let end_byte = slice.char_to_byte(end_char);
    let highlights = language.as_mut().map_or_else(Vec::new, |language| {
        language.highlights(rope, start_byte..end_byte)
    });
    let pending = language
        .as_ref()
        .is_some_and(|language| !language.finished());
    let (ranges, mut recording) = match visible {
        Some(previous) if pending => (previous.overlapping(start_byte..end_byte), None),
        _ => (highlights.as_slice(), visible),
    };
    let scopes = language.as_ref().map(LanguageAttachment::scopes);
    let mut syntax_styles = SyntaxStyles {
        ranges,
        scopes: scopes.as_deref().map_or(&[], Vec::as_slice),
    };

    let ranges = selection.map_or(&[][..], Selection::ranges);
    let first_range = ranges.partition_point(|range| {
        range.to() < start_char || (range.to() == start_char && range.from() != start_char)
    });
    let end_range = ranges.partition_point(|range| range.from() < end_char);
    let visible_ranges = &ranges[first_range..end_range];
    let selection_ranges = if let Some(ranges) = projected_selection {
        let start = ranges.partition_point(|range| range.end <= start_char);
        let ranges = &ranges[start..];
        let end = ranges.partition_point(|range| range.start < end_char);
        ranges[..end].to_vec()
    } else {
        visible_ranges
            .iter()
            .filter(|range| (!readonly || focused) && range.from() < range.to())
            .map(|range| range.from()..range.to())
            .collect()
    };
    let mut overlays = OverlayHighlighter::new([
        OverlayHighlights::Homogeneous {
            highlight: Highlight::new(0),
            ranges: selection_ranges,
        },
        OverlayHighlights::Homogeneous {
            highlight: Highlight::new(1),
            ranges: visible_ranges
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    selection.is_some_and(|selection| {
                        focused && first_range + index != selection.primary_index()
                    })
                })
                .map(|(_, range)| range.cursor(slice))
                .filter(|pos| start_char <= *pos && *pos < end_char)
                .map(|pos| pos..pos + 1)
                .collect(),
        },
    ]);
    let overlay_styles = [SELECTION_STYLE, "cursor"];
    let mut overlay_style = "";

    let mut rows = Vec::new();

    let mut hit_positions = Vec::new();
    let row_count = wrapped_rows.map_or_else(|| lines.len(), <[_]>::len);
    for index in 0..row_count {
        let (start_char, line) = if let Some(rows) = wrapped_rows {
            let row = &rows[index];
            (row.start, slice.slice(row.clone()))
        } else {
            let line = lines.start + index;
            (slice.line_to_char(line), slice.line(line))
        };
        let mut position = slice.char_to_byte(start_char);
        let mut column = 0;
        let mut spans: Vec<Span> = Vec::new();
        let mut hits = Vec::with_capacity(width);
        let mut painted = None;

        if let Some(rows) = &wrapped
            && rows.indicator_width > 0
            && rows.source_lines[index].is_none()
        {
            spans.push(Span {
                text: rows.indicator.into(),
                style: zess_ui::WRAP_INDICATOR_STYLE.into(),
                base_style: None,
            });
            hits.resize(rows.indicator_width, start_char);
        }

        let continuation = wrapped
            .as_ref()
            .is_some_and(|rows| rows.source_lines[index].is_none());
        let visible = viewport.horizontal_scroll..viewport.horizontal_scroll + width;
        let mut continues = false;
        for cell in display.cells(line, start_char, continuation) {
            let pos = cell.position;
            if (cell.starts_row && pos != start_char)
                || (cell.grapheme.len_chars() == 0 && pos != slice.len_chars())
            {
                continues = true;
                break;
            }
            cell.paint_hints(&mut spans, &mut hits, &visible);
            column = cell.column;
            if cell.line_end {
                break;
            }
            let grapheme_width = cell.width;
            while overlays.next_event_offset() <= pos {
                let (event, highlights) = overlays.advance();
                if matches!(event, HighlightEvent::Refresh) {
                    overlay_style = "";
                }
                if let Some(highlight) = highlights.last() {
                    overlay_style = overlay_styles[highlight.idx()];
                }
            }
            let visible_start = column.max(visible.start);
            let visible_end = (column + grapheme_width).min(visible.end);

            if visible_start < visible_end {
                let grapheme = std::borrow::Cow::<str>::from(cell.grapheme);
                let grapheme = grapheme.as_ref();
                painted.get_or_insert(position..position).end = position + grapheme.len();
                let label = jump_labels.get(&pos);
                let (style, base_style) = if label.is_some() {
                    (JUMP_LABEL_STYLE, None)
                } else {
                    let syntax = syntax_styles.style_at(position);
                    if overlay_style.is_empty() {
                        (syntax, None)
                    } else {
                        (overlay_style, (!syntax.is_empty()).then_some(syntax))
                    }
                };

                hits.extend(std::iter::repeat_n(pos, visible_end - visible_start));
                let value = if let Some(label) = label {
                    format!("{label}{}", " ".repeat(visible_end - visible_start - 1))
                } else if grapheme == "\t"
                    || visible_start != column
                    || visible_end != column + grapheme_width
                {
                    " ".repeat(visible_end - visible_start)
                } else if UnicodeWidthStr::width(grapheme) == 0 {
                    " ".into()
                } else if grapheme.chars().any(char::is_control) {
                    grapheme.chars().map(printable_character).collect()
                } else {
                    grapheme.into()
                };

                if let Some(last) = spans
                    .last_mut()
                    .filter(|span| span.style == style && span.base_style.as_deref() == base_style)
                {
                    last.text.push_str(&value);
                } else {
                    spans.push(Span {
                        base_style: base_style.map(str::to_owned),
                        text: value,
                        style: style.into(),
                    });
                }
            }

            column += grapheme_width;
            position += cell.grapheme.len_bytes();

            if column >= visible.end {
                break;
            }
        }

        if let (Some(visible), Some(bytes)) = (&mut recording, painted) {
            visible.record(&highlights, bytes);
        }

        let end_char = start_char + helix_core::line_ending::rope_end_without_line_ending(&line);
        if hits.len() < width
            && column >= viewport.horizontal_scroll
            && end_char < start_char + line.len_chars()
            && projected_selection.is_some_and(|ranges| {
                let index = ranges.partition_point(|range| range.end <= end_char);
                ranges
                    .get(index)
                    .is_some_and(|range| range.start < start_char + line.len_chars())
            })
        {
            spans.push(Span {
                text: " ".into(),
                style: SELECTION_STYLE.into(),
                base_style: None,
            });
        }
        let fill = if continues {
            hits.last().copied().unwrap_or(end_char)
        } else {
            end_char
        };
        hits.resize(width, fill);
        hit_positions.push(hits);
        rows.push(FrameRow { spans });
    }

    (rows, hit_positions)
}
