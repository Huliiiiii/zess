use std::{
    ops::Range,
    path::Path,
    sync::{
        Arc, OnceLock, Weak,
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread,
};

use anyhow::{Context, Result, anyhow};
use helix_core::{
    ChangeSet, Language, Operation, Rope, RopeSlice, Selection, indent::IndentStyle,
    movement::Direction, syntax::Syntax,
};
use zess_error::SharedError;
use zess_plugin::OutlineSymbol;

use crate::SyntaxObject;

#[cfg(test)]
mod tests;

pub(crate) mod config;
mod helix;

pub use helix::HelixSyntaxProvider;

pub(crate) const SYNTAX_UNAVAILABLE: &str = "Syntax tree is unavailable in the current buffer";

/// Owns language resources, grammar loading, and syntax queries.
///
/// Implementations may load resources while parsing, updating, or querying syntax.
/// Language IDs and syntax values must be used with the provider that produced them.
pub trait SyntaxProvider: Send + Sync {
    fn language_for_path(&self, path: &Path) -> Option<Language>;
    fn language_for_name(&self, name: &str) -> Option<Language>;
    fn config(&self, language: Language) -> &helix_core::syntax::config::LanguageConfiguration;
    fn language_server(
        &self,
        _name: &str,
    ) -> Option<&helix_core::syntax::config::LanguageServerConfiguration> {
        None
    }
    fn has_outline(&self, language: Language) -> bool;
    fn parse(&self, rope: &Rope, language: Language) -> Result<Syntax>;
    fn update(
        &self,
        syntax: &mut Syntax,
        old: &Rope,
        new: &Rope,
        changes: &ChangeSet,
    ) -> Result<()>;
    fn highlights(
        &self,
        syntax: &Syntax,
        rope: &Rope,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, usize)>;
    fn outline(&self, syntax: &Syntax, rope: &Rope) -> Vec<OutlineSymbol>;
    fn move_to_text_object(
        &self,
        syntax: &Syntax,
        text: RopeSlice<'_>,
        range: helix_core::Range,
        capture: &str,
        direction: Direction,
        count: usize,
    ) -> helix_core::Range;
    fn scopes(&self) -> Arc<Vec<String>>;
}

struct SyntaxEdits {
    old: Rope,
    changes: Vec<ChangeSet>,
}

impl SyntaxEdits {
    fn new(old: &Rope, changes: &ChangeSet) -> Self {
        Self {
            old: old.clone(),
            changes: vec![changes.clone()],
        }
    }
}

enum ParseWork {
    Full,
    Incremental { syntax: Syntax, edits: SyntaxEdits },
}

impl ParseWork {
    fn run(self, provider: &dyn SyntaxProvider, language: Language, rope: &Rope) -> Result<Syntax> {
        match self {
            Self::Full => provider.parse(rope, language),
            Self::Incremental { mut syntax, edits } => {
                let changes = edits
                    .changes
                    .into_iter()
                    .reduce(ChangeSet::compose)
                    .unwrap();
                provider.update(&mut syntax, &edits.old, rope, &changes)?;
                Ok(syntax)
            }
        }
    }
}

enum SyntaxState {
    Dormant,
    Pending(ParseWork),
    Running {
        result: Receiver<Result<Syntax>>,
        _subscription: Arc<()>,
        edits: Option<SyntaxEdits>,
    },
    Ready(Syntax),
    Unavailable(SharedError),
}

impl From<Result<Syntax>> for SyntaxState {
    fn from(result: Result<Syntax>) -> Self {
        match result {
            Ok(syntax) => Self::Ready(syntax),
            Err(error) => Self::Unavailable(error.into()),
        }
    }
}

struct ParseRequest {
    provider: Arc<dyn SyntaxProvider>,
    language: Language,
    rope: Rope,
    work: ParseWork,
    result: mpsc::Sender<Result<Syntax>>,
    subscription: Weak<()>,
}

fn parser() -> Result<&'static SyncSender<ParseRequest>, SharedError> {
    static PARSER: OnceLock<Result<SyncSender<ParseRequest>, SharedError>> = OnceLock::new();
    PARSER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<ParseRequest>(4);
            thread::Builder::new()
                .name("zess-syntax".into())
                .spawn(move || {
                    for request in receiver {
                        if request.subscription.strong_count() == 0 {
                            continue;
                        }
                        let syntax = request.work.run(
                            request.provider.as_ref(),
                            request.language,
                            &request.rope,
                        );
                        let _ = request.result.send(syntax);
                    }
                })
                .context("cannot start syntax parser")?;
            Ok(sender)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Ordered byte ranges and scope IDs for the last frame with a ready syntax tree.
/// These are only used for painting, never for syntax-dependent commands.
#[derive(Clone, Default)]
pub(super) struct VisibleHighlights {
    spans: Vec<(Range<usize>, usize)>,
}

impl VisibleHighlights {
    pub(super) fn copy_from(&mut self, source: &Self) {
        self.spans.clone_from(&source.spans);
    }

    pub(super) fn clear(&mut self) {
        self.spans.clear();
    }

    pub(super) fn begin_frame(&mut self, language: Option<&LanguageAttachment>) {
        if language.is_none_or(LanguageAttachment::finished) {
            self.clear();
        }
    }

    pub(super) fn overlapping(&self, bytes: Range<usize>) -> &[(Range<usize>, usize)] {
        overlapping_spans(&self.spans, bytes)
    }

    pub(super) fn record(&mut self, highlights: &[(Range<usize>, usize)], bytes: Range<usize>) {
        for (span, scope) in overlapping_spans(highlights, bytes.clone()) {
            let start = span.start.max(bytes.start);
            let end = span.end.min(bytes.end);
            self.spans.push((start..end, *scope));
        }
    }

    pub(super) fn map(&mut self, old: &Rope, changes: &ChangeSet) {
        if self.spans.is_empty() {
            return;
        }

        let mut mapped = Vec::with_capacity(self.spans.len());
        let mut old_char = 0;
        let mut old_byte = 0;
        let mut new_byte = 0;
        for operation in changes.changes() {
            match operation {
                Operation::Retain(count) => {
                    old_char += count;
                    let end = old.char_to_byte(old_char);
                    // Splitting at retain boundaries leaves inserted bytes unstyled.
                    for (span, scope) in self.overlapping(old_byte..end) {
                        let from = span.start.max(old_byte) - old_byte;
                        let to = span.end.min(end) - old_byte;
                        mapped.push((new_byte + from..new_byte + to, *scope));
                    }
                    new_byte += end - old_byte;
                    old_byte = end;
                }
                Operation::Delete(count) => {
                    old_char += count;
                    old_byte = old.char_to_byte(old_char);
                }
                Operation::Insert(text) => new_byte += text.len(),
            }
        }
        self.spans = mapped;
    }
}

fn overlapping_spans(
    spans: &[(Range<usize>, usize)],
    bytes: Range<usize>,
) -> &[(Range<usize>, usize)] {
    let first = spans.partition_point(|(span, _)| span.end <= bytes.start);
    let spans = &spans[first..];
    let count = spans.partition_point(|(span, _)| span.start < bytes.end);
    &spans[..count]
}

pub(crate) struct LanguageAttachment {
    provider: Arc<dyn SyntaxProvider>,
    language: Language,
    syntax: SyntaxState,
    outline: Option<Vec<OutlineSymbol>>,
}

impl LanguageAttachment {
    pub(crate) fn new(language: Language, provider: Arc<dyn SyntaxProvider>) -> Self {
        Self {
            provider,
            language,
            syntax: SyntaxState::Dormant,
            outline: None,
        }
    }

    pub(crate) fn without_syntax(&self) -> Self {
        Self::new(self.language, self.provider.clone())
    }

    pub(crate) fn id(&self) -> &str {
        &self.config().language_id
    }

    pub(crate) fn config(&self) -> &helix_core::syntax::config::LanguageConfiguration {
        self.provider.config(self.language)
    }

    pub(crate) fn has_outline(&self) -> bool {
        self.provider.has_outline(self.language)
    }

    pub(crate) fn indentation(&self) -> Option<(IndentStyle, usize)> {
        let indent = self.config().indent.as_ref()?;
        Some((IndentStyle::from_str(&indent.unit), indent.tab_width))
    }

    pub(crate) const fn error(&self) -> Option<&SharedError> {
        match &self.syntax {
            SyntaxState::Unavailable(error) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn request(&mut self) {
        if matches!(self.syntax, SyntaxState::Dormant) {
            self.syntax = SyntaxState::Pending(ParseWork::Full);
        }
    }

    pub(crate) const fn finished(&self) -> bool {
        matches!(
            self.syntax,
            SyntaxState::Ready(_) | SyntaxState::Unavailable(_)
        )
    }

    fn receive(&mut self) -> bool {
        let SyntaxState::Running { result, edits, .. } = &mut self.syntax else {
            return false;
        };
        let result = match result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(error @ TryRecvError::Disconnected) => {
                Err(error).context("syntax parser stopped without a result")
            }
        };

        if let Some(edits) = edits.take() {
            self.syntax = SyntaxState::Pending(result.map_or(ParseWork::Full, |syntax| {
                ParseWork::Incremental { syntax, edits }
            }));
            return false;
        }

        self.syntax = result.into();
        true
    }

    pub(crate) fn poll(&mut self, rope: &Rope) -> bool {
        if self.receive() {
            return true;
        }
        if !matches!(self.syntax, SyntaxState::Pending(_)) {
            return false;
        }

        let sender = match parser() {
            Ok(sender) => sender,
            Err(error) => {
                self.syntax = SyntaxState::Unavailable(error);
                return true;
            }
        };
        let SyntaxState::Pending(work) =
            std::mem::replace(&mut self.syntax, SyntaxState::Pending(ParseWork::Full))
        else {
            unreachable!()
        };
        let (result, receiver) = mpsc::channel();
        let subscription = Arc::new(());
        match sender.try_send(ParseRequest {
            provider: self.provider.clone(),
            language: self.language,
            rope: rope.clone(),
            work,
            result,
            subscription: Arc::downgrade(&subscription),
        }) {
            Ok(()) => {
                self.syntax = SyntaxState::Running {
                    result: receiver,
                    _subscription: subscription,
                    edits: None,
                };
                false
            }
            Err(TrySendError::Full(request)) => {
                self.syntax = SyntaxState::Pending(request.work);
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.syntax = SyntaxState::Unavailable(anyhow!("syntax parser stopped").into());
                true
            }
        }
    }

    const fn ready_syntax(&self) -> Option<&Syntax> {
        match &self.syntax {
            SyntaxState::Ready(syntax) => Some(syntax),
            _ => None,
        }
    }

    fn prepare_command_syntax(&mut self, rope: &Rope) {
        self.receive();
        if !self.finished() {
            let work =
                match std::mem::replace(&mut self.syntax, SyntaxState::Pending(ParseWork::Full)) {
                    SyntaxState::Pending(work) => work,
                    SyntaxState::Dormant | SyntaxState::Running { .. } => ParseWork::Full,
                    _ => unreachable!(),
                };
            self.syntax = work.run(self.provider.as_ref(), self.language, rope).into();
        }
    }

    /// Explicit syntax-dependent commands need the current tree to finish the operation.
    pub(crate) fn syntax_for_command(&mut self, rope: &Rope) -> Option<&Syntax> {
        self.prepare_command_syntax(rope);
        self.ready_syntax()
    }

    pub(crate) fn move_to_text_object(
        &mut self,
        rope: &Rope,
        selection: &Selection,
        object: SyntaxObject,
        direction: Direction,
        count: usize,
        extend: bool,
    ) -> Result<Selection> {
        self.prepare_command_syntax(rope);
        let syntax = self.ready_syntax().ok_or_else(|| {
            self.error().map_or_else(
                || anyhow!(SYNTAX_UNAVAILABLE),
                |error| anyhow::Error::new(error.clone()).context(SYNTAX_UNAVAILABLE),
            )
        })?;
        let text = rope.slice(..);
        let capture = object.capture_name();
        let selection = selection.clone().transform(|range| {
            let destination = self
                .provider
                .move_to_text_object(syntax, text, range, capture, direction, count);
            if destination == range {
                return range;
            }
            if extend {
                let head = if destination.head < range.anchor {
                    destination.anchor
                } else {
                    destination.head
                };
                helix_core::Range::new(range.anchor, head)
            } else {
                destination.with_direction(direction)
            }
        });
        Ok(selection.ensure_invariants(text))
    }

    pub(crate) fn update(&mut self, old: &Rope, changes: &ChangeSet) {
        if changes.is_empty() {
            return;
        }
        self.outline = None;
        match &mut self.syntax {
            SyntaxState::Dormant | SyntaxState::Pending(ParseWork::Full) => {}
            SyntaxState::Pending(ParseWork::Incremental { edits, .. }) => {
                edits.changes.push(changes.clone());
            }
            SyntaxState::Running { edits, .. } => match edits {
                Some(edits) => edits.changes.push(changes.clone()),
                None => *edits = Some(SyntaxEdits::new(old, changes)),
            },
            SyntaxState::Ready(_) => {
                let SyntaxState::Ready(syntax) =
                    std::mem::replace(&mut self.syntax, SyntaxState::Pending(ParseWork::Full))
                else {
                    unreachable!()
                };
                self.syntax = SyntaxState::Pending(ParseWork::Incremental {
                    syntax,
                    edits: SyntaxEdits::new(old, changes),
                });
            }
            SyntaxState::Unavailable(_) => {
                self.syntax = SyntaxState::Pending(ParseWork::Full);
            }
        }
    }

    pub(crate) fn scopes(&self) -> Arc<Vec<String>> {
        self.provider.scopes()
    }

    pub(crate) fn highlights(
        &mut self,
        rope: &Rope,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, usize)> {
        self.request();
        self.ready_syntax().map_or_else(Vec::new, |syntax| {
            self.provider.highlights(syntax, rope, range)
        })
    }

    pub(crate) fn outline(&mut self, rope: &Rope) -> Vec<OutlineSymbol> {
        if let Some(outline) = &self.outline {
            return outline.clone();
        }
        let provider = self.provider.clone();
        let symbols = self
            .syntax_for_command(rope)
            .map_or_else(Vec::new, |syntax| provider.outline(syntax, rope));
        self.outline = Some(symbols.clone());
        symbols
    }
}
