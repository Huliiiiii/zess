use std::sync::{Arc, OnceLock};

use anyhow::{Result, ensure};
use helix_core::{Range, Rope, Selection};
use serde_json::Value;
use steel::{
    SteelVal,
    rerrs::{ErrorKind, SteelErr},
    rvals::{
        Custom, CustomType, FromSteelVal, IntoSteelVal, Result as SteelResult, as_underlying_type,
    },
    steel_vm::{engine::Engine, register_fn::RegisterFn},
};
use zess_plugin::{BufferId, CommandImplementation, ItemSelection, ViewId};
use zess_protocol::document::{DocumentChange, DocumentOrigin};
use zess_text::{TextBuffer, TrackedSelection};

use super::{CommandOutput, ScriptRuntime, bridge, registration::active_registry};

macro_rules! editor_value {
    ($type:ty) => {
        impl Custom for $type {
            fn equality_hint(&self, other: &dyn CustomType) -> bool {
                as_underlying_type::<Self>(other) == Some(self)
            }
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Buffer(BufferId);
editor_value!(Buffer);

#[derive(Clone, Copy, PartialEq, Eq)]
struct View {
    client: Option<u64>,
    id: ViewId,
}
editor_value!(View);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Page {
    buffer: Buffer,
    view: View,
}
editor_value!(Page);

#[derive(Clone)]
struct Snapshot {
    buffer: Buffer,
    version: u64,
    readonly: bool,
    rope: Rope,
}
impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.buffer == other.buffer
            && self.version == other.version
            && self.readonly == other.readonly
    }
}
editor_value!(Snapshot);

#[derive(Clone, PartialEq)]
struct TextSelection {
    snapshot: Snapshot,
    ranges: Selection,
}
editor_value!(TextSelection);

#[derive(Clone)]
struct Tracking {
    buffer: Buffer,
    handle: Arc<OnceLock<TrackedSelection>>,
}
impl PartialEq for Tracking {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handle, &other.handle)
    }
}
editor_value!(Tracking);

#[derive(Clone, PartialEq)]
struct Replacement {
    selection: TextSelection,
    insert: String,
}
editor_value!(Replacement);

enum PageSelection {
    Text(TextSelection),
    Items(ItemSelection),
}

pub(super) struct CommandContext {
    page: Page,
    selection: PageSelection,
    changes: Vec<DocumentChange>,
    tracking: Vec<(Tracking, Selection)>,
}

fn error(message: &str) -> SteelErr {
    SteelErr::new(ErrorKind::Generic, message.into())
}

impl CommandContext {
    fn text(&self) -> SteelResult<&TextSelection> {
        match &self.selection {
            PageSelection::Text(text) => Ok(text),
            PageSelection::Items(_) => Err(error("the current page has no text document")),
        }
    }

    fn check_snapshot(&self, snapshot: &Snapshot) -> SteelResult<()> {
        let current = &self.text()?.snapshot;
        if current != snapshot {
            return Err(error(
                "the snapshot is not from the current document version",
            ));
        }
        Ok(())
    }

    fn track(&mut self, selection: TextSelection) -> SteelResult<Tracking> {
        self.check_snapshot(&selection.snapshot)?;
        let tracked = Tracking {
            buffer: self.page.buffer,
            handle: Arc::new(OnceLock::new()),
        };
        self.tracking.push((tracked.clone(), selection.ranges));
        Ok(tracked)
    }

    fn tracked_selection(&self, tracked: &Tracking) -> SteelResult<TextSelection> {
        if tracked.buffer != self.page.buffer {
            return Err(error("the tracked selection belongs to another buffer"));
        }
        let ranges = if let Some(handle) = tracked.handle.get() {
            handle.selection()
        } else {
            self.tracking
                .iter()
                .find(|(pending, _)| Arc::ptr_eq(&pending.handle, &tracked.handle))
                .map(|(_, ranges)| ranges.clone())
                .ok_or_else(|| error("the tracking command failed"))?
        };
        Ok(TextSelection {
            snapshot: self.text()?.snapshot.clone(),
            ranges,
        })
    }

    fn edit(&mut self, replacements: Vec<Replacement>) -> SteelResult<()> {
        if self.text()?.snapshot.readonly {
            return Err(error("the document is read-only"));
        }
        for replacement in &replacements {
            self.check_snapshot(&replacement.selection.snapshot)?;
        }
        for Replacement { selection, insert } in replacements {
            self.changes
                .extend(selection.ranges.iter().map(|range| DocumentChange {
                    start: range.from(),
                    end: range.to(),
                    insert: insert.clone(),
                }));
        }
        Ok(())
    }
}

fn with_context<T>(
    id: usize,
    apply: impl FnOnce(&mut CommandContext) -> SteelResult<T>,
) -> SteelResult<T> {
    let registry = active_registry(id)?;
    let mut registry = registry.borrow_mut();
    if registry.runtime.in_subscriber() {
        return Err(error(
            "event subscribers cannot access the publishing command's editor",
        ));
    }
    let context = registry
        .editor
        .as_mut()
        .ok_or_else(|| error("this command needs a current page or a synchronized document"))?;
    apply(context)
}

pub(super) fn register(engine: &mut Engine, id: usize) {
    engine.register_fn("current-page", move || {
        with_context(id, |context| Ok(context.page))
    });
    engine.register_fn("page-buffer", |page: &Page| page.buffer);
    engine.register_fn("page-view", |page: &Page| page.view);
    engine.register_fn("buffer-id", |buffer: &Buffer| buffer.0);
    engine.register_fn("view-id", |view: &View| view.id);
    engine.register_fn("snapshot", move |buffer: &Buffer| {
        with_context(id, |context| {
            if *buffer != context.page.buffer {
                return Err(error("the buffer is not on the current page"));
            }
            Ok(context.text()?.snapshot.clone())
        })
    });
    engine.register_fn("snapshot-text", |snapshot: &Snapshot| {
        snapshot.rope.to_string()
    });
    engine.register_fn("snapshot-version", |snapshot: &Snapshot| snapshot.version);
    engine.register_fn("snapshot-readonly?", |snapshot: &Snapshot| {
        snapshot.readonly
    });
    engine.register_fn(
        "snapshot-range",
        |snapshot: &Snapshot, start: usize, end: usize| {
            if start > end || end > snapshot.rope.len_chars() {
                return Err(error("invalid character range in text snapshot"));
            }
            Ok(TextSelection {
                snapshot: snapshot.clone(),
                ranges: Selection::single(start, end),
            })
        },
    );

    engine.register_fn("selection", move |page: &Page| {
        with_context(id, |context| {
            if *page != context.page {
                return Err(error("the page is not current"));
            }
            match &context.selection {
                PageSelection::Text(text) => text.clone().into_steelval(),
                PageSelection::Items(items) => bridge::Selection(items.clone()).into_steelval(),
            }
        })
    });
    engine.register_fn("selection-text", |selection: &TextSelection| {
        selection
            .ranges
            .fragments(selection.snapshot.rope.slice(..))
            .map(std::borrow::Cow::into_owned)
            .collect::<Vec<_>>()
    });
    engine.register_fn("selection-ranges", |selection: &TextSelection| {
        selection
            .ranges
            .iter()
            .map(|range| TextSelection {
                snapshot: selection.snapshot.clone(),
                ranges: Selection::from(*range),
            })
            .collect::<Vec<_>>()
    });
    engine.register_fn("selection-primary-index", |selection: &TextSelection| {
        selection.ranges.primary_index()
    });
    engine.register_fn("range-anchor", |selection: &TextSelection| {
        selection.ranges.primary().anchor
    });
    engine.register_fn("range-head", |selection: &TextSelection| {
        selection.ranges.primary().head
    });
    engine.register_fn("track-selection", move |selection: TextSelection| {
        with_context(id, |context| context.track(selection))
    });
    engine.register_fn("tracked-selection", move |tracked: &Tracking| {
        with_context(id, |context| context.tracked_selection(tracked))
    });

    engine.register_fn("replace", |selection: TextSelection, insert: String| {
        Replacement { selection, insert }
    });
    engine.register_fn("edit", move |value: SteelVal| {
        let replacements = match &value {
            SteelVal::ListV(_) | SteelVal::VectorV(_) => Vec::<Replacement>::from_steelval(&value)?,
            _ => vec![Replacement::from_steelval(&value)?],
        };
        with_context(id, |context| context.edit(replacements))
    });
}

impl ScriptRuntime {
    pub fn is_script_command(&self, name: &str) -> bool {
        matches!(
            self.registry.borrow().plugins.lookup_command(name),
            Ok((
                _,
                CommandImplementation::External(_) | CommandImplementation::SelectedLines(_)
            ))
        )
    }

    fn command_on_page(
        &mut self,
        name: &str,
        argument: &Value,
        page: Page,
        selection: PageSelection,
    ) -> Result<(CommandOutput, CommandContext)> {
        self.registry.borrow_mut().editor = Some(CommandContext {
            page,
            selection,
            changes: Vec::new(),
            tracking: Vec::new(),
        });
        let result = self.command(name, argument);
        let context = self
            .registry
            .borrow_mut()
            .editor
            .take()
            .expect("the command owns its editor context until it returns");
        Ok((result?, context))
    }

    pub fn command_on_items(
        &mut self,
        name: &str,
        argument: &Value,
        buffer: BufferId,
        view: ViewId,
        selection: &ItemSelection,
    ) -> Result<CommandOutput> {
        let page = Page {
            buffer: Buffer(buffer),
            view: View {
                client: None,
                id: view,
            },
        };
        self.command_on_page(
            name,
            argument,
            page,
            PageSelection::Items(selection.clone()),
        )
        .map(|(output, _)| output)
    }

    pub fn command_on_document(
        &mut self,
        name: &str,
        argument: &Value,
        buffer: BufferId,
        text: &mut TextBuffer,
        origin: &DocumentOrigin,
        client: Option<u64>,
    ) -> Result<CommandOutput> {
        let selection = &origin.selection;
        ensure!(
            selection.primary < selection.ranges.len()
                && selection.ranges.iter().all(|range| {
                    range.anchor <= text.rope().len_chars() && range.head <= text.rope().len_chars()
                }),
            "invalid document selection"
        );
        let ranges = Selection::new(
            selection
                .ranges
                .iter()
                .map(|range| Range::new(range.anchor, range.head))
                .collect(),
            selection.primary,
        );
        ensure!(
            ranges.len() == selection.ranges.len(),
            "overlapping document selections"
        );
        let page = Page {
            buffer: Buffer(buffer),
            view: View {
                client,
                id: origin.view_id,
            },
        };
        let snapshot = Snapshot {
            buffer: page.buffer,
            version: text.document_version(),
            readonly: text.readonly(),
            rope: text.rope().clone(),
        };
        let (output, context) = self.command_on_page(
            name,
            argument,
            page,
            PageSelection::Text(TextSelection { snapshot, ranges }),
        )?;
        let CommandContext {
            mut changes,
            tracking,
            ..
        } = context;
        changes.sort_by_key(|change| change.start);
        ensure!(
            changes.windows(2).all(|pair| pair[0].end <= pair[1].start),
            "overlapping text replacements"
        );
        for (tracked, ranges) in tracking {
            tracked.handle.get_or_init(|| text.track_selection(ranges));
        }
        if !changes.is_empty() {
            text.apply_document_changes(&changes, Some(origin), client)?;
            text.finish_document_edit();
        }
        Ok(output)
    }
}
