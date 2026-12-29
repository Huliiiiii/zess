use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};
use helix_core::{
    Range, Selection, SmallVec, Transaction, char_idx_at_visual_offset, comment,
    doc_formatter::TextFormat,
    graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
    movement::{Direction, Movement},
    surround,
    text_annotations::TextAnnotations,
    textobject::{self, TextObject},
    unicode::segmentation::UnicodeSegmentation,
    visual_offset_from_block,
};
use helix_stdx::rope::RopeSliceExt;
use zess_plugin::CommandCount;
use zess_protocol::ProjectHistoryDirection;

use super::{
    ClipboardRead, InsertEvent, InsertPlayback, InsertRecording, InsertReplay, PendingInput,
    ScrollIntent, SyntaxObject, TextBuffer, TextCommand, TextEffect, TextInput, TextMode,
    TextPromptKind, document,
    language::{LanguageAttachment, SYNTAX_UNAVAILABLE},
};

impl TextCommand {
    const fn count_digit(self) -> Option<u8> {
        match self {
            Self::Count0 => Some(0),
            Self::Count1 => Some(1),
            Self::Count2 => Some(2),
            Self::Count3 => Some(3),
            Self::Count4 => Some(4),
            Self::Count5 => Some(5),
            Self::Count6 => Some(6),
            Self::Count7 => Some(7),
            Self::Count8 => Some(8),
            Self::Count9 => Some(9),
            _ => None,
        }
    }

    pub const fn requires_write(self) -> bool {
        matches!(
            self,
            Self::Insert
                | Self::Append
                | Self::InsertLineStart
                | Self::AppendLineEnd
                | Self::OpenBelow
                | Self::OpenAbove
                | Self::AddNewlineAbove
                | Self::AddNewlineBelow
                | Self::Change
                | Self::ChangeWithoutYank
                | Self::Delete
                | Self::DeleteWithoutYank
                | Self::PasteAfter
                | Self::PasteBefore
                | Self::ReplaceWithYank
                | Self::ReplaceCharacter
                | Self::Undo
                | Self::Redo
                | Self::DeleteBackward
                | Self::DeleteForward
                | Self::InsertNewline
                | Self::InsertTab
                | Self::Indent
                | Self::Unindent
                | Self::Join
                | Self::JoinSelectSpace
                | Self::SwitchCase
                | Self::Lowercase
                | Self::Uppercase
                | Self::RepeatInsert
                | Self::SurroundAdd
                | Self::SurroundReplace
                | Self::SurroundDelete
                | Self::ToggleComments
                | Self::ToggleBlockComments
                | Self::ToggleLineComments
        )
    }

    const fn pending_input(self) -> PendingInput {
        match self {
            Self::FindForward => PendingInput::Find {
                direction: Direction::Forward,
                till: false,
            },
            Self::FindBackward => PendingInput::Find {
                direction: Direction::Backward,
                till: false,
            },
            Self::TillForward => PendingInput::Find {
                direction: Direction::Forward,
                till: true,
            },
            Self::TillBackward => PendingInput::Find {
                direction: Direction::Backward,
                till: true,
            },
            Self::ReplaceCharacter => PendingInput::ReplaceCharacter,
            Self::SelectRegister => PendingInput::Register,
            Self::TextObjectInside => PendingInput::TextObject(TextObject::Inside),
            Self::TextObjectAround => PendingInput::TextObject(TextObject::Around),
            Self::SurroundAdd => PendingInput::SurroundAdd,
            Self::SurroundReplace => PendingInput::SurroundReplace,
            Self::SurroundDelete => PendingInput::SurroundDelete,
            _ => PendingInput::None,
        }
    }
}

impl TextBuffer {
    fn newline_comment_prefix(&mut self, pos: usize) -> Option<String> {
        let language = self.language.as_mut()?;
        let tokens = language.config().comment_tokens.as_deref()?;
        let slice = self.rope.slice(..);
        let row = slice.char_to_line(pos);
        let token = comment::get_comment_token(slice, tokens, row)?;
        let line = slice.line(row);
        let indentation = line.first_non_whitespace_char()?;
        let token_start = slice.line_to_byte(row) + line.char_to_byte(indentation);
        let token_end = token_start + token.len();
        if slice.char_to_byte(pos) < token_end {
            return None;
        }

        let prefix = format!("{}{token} ", line.slice(..indentation));
        if let Some(syntax) = language.syntax_for_command(&self.rope) {
            // The root syntax owns the configured token even when the comment has an injection.
            let node = syntax.tree().root_node().descendant_for_byte_range(
                u32::try_from(token_start).ok()?,
                u32::try_from(token_end).ok()?,
            );
            let starts_comment = std::iter::successors(node, helix_core::tree_sitter::Node::parent)
                .any(|node| {
                    node.start_byte() as usize == token_start && node.kind().contains("comment")
                });
            if !starts_comment {
                return None;
            }
        }

        Some(prefix)
    }

    fn toggle_comments(&mut self, id: u64, command: TextCommand) -> Result<()> {
        let selection = self.views[&id].selection.clone();
        let config = self.language.as_ref().map(LanguageAttachment::config);
        let line_tokens = config.and_then(|config| config.comment_tokens.as_deref());
        let block_tokens = config.and_then(|config| config.block_comment_tokens.as_deref());
        let slice = self.rope.slice(..);
        let row = slice.char_to_line(selection.primary().cursor(slice));
        let line_token = line_tokens.and_then(|tokens| {
            comment::get_comment_token(slice, tokens, row)
                .or_else(|| tokens.first().map(String::as_str))
        });
        let transaction = if let Some(tokens) = &block_tokens
            && command == TextCommand::ToggleBlockComments
        {
            comment::toggle_block_comments(&self.rope, &selection, tokens)
        } else if let Some(tokens) = &block_tokens
            && command == TextCommand::ToggleComments
        {
            let split = comment::split_lines_of_selection(self.rope.slice(..), &selection);
            let (lines_commented, lines) =
                comment::find_block_comments(tokens, self.rope.slice(..), &split);
            let (selection_commented, changes) =
                comment::find_block_comments(tokens, self.rope.slice(..), &selection);
            if lines_commented {
                comment::create_block_comment_transaction(&self.rope, &split, true, lines).0
            } else if selection_commented {
                comment::create_block_comment_transaction(&self.rope, &selection, true, changes).0
            } else {
                comment::toggle_line_comments(&self.rope, &selection, line_token)
            }
        } else {
            comment::toggle_line_comments(&self.rope, &selection, line_token)
        };
        self.apply(id, transaction, None)?;
        self.views.get_mut(&id).unwrap().mode = TextMode::Normal;
        Ok(())
    }

    fn goto_file_boundary(
        &mut self,
        id: u64,
        command: TextCommand,
        explicit_count: Option<usize>,
    ) -> bool {
        let slice = self.rope.slice(..);
        let excerpts = self.views[&id].editable_excerpts.as_ref();
        let line = match explicit_count {
            Some(count) => count.saturating_sub(1),
            None if command == TextCommand::GotoFileStart => excerpts
                .and_then(|excerpts| excerpts.ranges().first())
                .map_or(0, |range| slice.char_to_line(range.start)),
            None => excerpts
                .and_then(|excerpts| excerpts.ranges().last())
                .map_or_else(
                    || slice.len_lines() - 1,
                    |range| slice.char_to_line(range.end),
                ),
        };
        let pos = slice.line_to_char(line.min(slice.len_lines() - 1));
        let extend = self.views[&id].mode == TextMode::Select;
        let selection = self.views[&id]
            .selection
            .clone()
            .transform(|range| range.put_cursor(slice, pos, extend));

        self.views
            .get_mut(&id)
            .unwrap()
            .select_if_changed(selection.ensure_invariants(slice), ScrollIntent::Jump)
    }

    fn select_lines_above(&mut self, id: u64, count: usize) {
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        view.selection = view
            .selection
            .clone()
            .transform(|range| {
                let (first, last) = range.line_range(slice);
                let end = slice.line_to_char((last + 1).min(slice.len_lines()));
                let selected = range.from() == slice.line_to_char(first) && range.to() == end;
                Range::new(
                    end,
                    slice.line_to_char(first.saturating_sub(count - usize::from(!selected))),
                )
            })
            .ensure_invariants(slice);
    }

    fn change_indentation(&mut self, id: u64, command: TextCommand, count: usize) -> Result<()> {
        let (style, tab_width) = self.indentation();
        let indent_width = style.indent_width(tab_width);
        let slice = self.rope.slice(..);
        let mut lines = self.views[&id]
            .selection
            .iter()
            .flat_map(|range| {
                let (first, last) = range.line_range(slice);
                first..=last
            })
            .collect::<Vec<_>>();
        lines.sort_unstable();
        lines.dedup();
        let transaction = Transaction::change(
            &self.rope,
            lines.into_iter().filter_map(|row| {
                let line = slice.line(row);
                let start = slice.line_to_char(row);
                if command == TextCommand::Indent {
                    if line.chars().all(char::is_whitespace) {
                        return None;
                    }
                    let offset = match style {
                        helix_core::indent::IndentStyle::Spaces(_) => {
                            line.chars()
                                .take_while(|ch| matches!(ch, ' ' | '\t'))
                                .count()
                                % indent_width
                        }
                        helix_core::indent::IndentStyle::Tabs => 0,
                    };
                    let indent = style.as_str().repeat(count);
                    Some((start, start, Some(indent[offset..].into())))
                } else {
                    let mut width = 0;
                    let mut end = start;
                    for ch in line.chars() {
                        match ch {
                            ' ' => width += 1,
                            '\t' => width = (width / tab_width + 1) * tab_width,
                            _ => break,
                        }
                        end += 1;
                        if width >= count * indent_width {
                            break;
                        }
                    }
                    (end > start).then_some((start, end, None))
                }
            }),
        );
        self.apply(id, transaction, None)
    }

    fn change_case(&mut self, id: u64, command: TextCommand) -> Result<()> {
        let transaction =
            Transaction::change_by_selection(&self.rope, &self.views[&id].selection, |range| {
                let text = range.fragment(self.rope.slice(..));
                let value = match command {
                    TextCommand::Lowercase => text.to_lowercase(),
                    TextCommand::Uppercase => text.to_uppercase(),
                    _ => text
                        .chars()
                        .map(|ch| {
                            if ch.is_lowercase() {
                                ch.to_uppercase().collect::<String>()
                            } else {
                                ch.to_lowercase().collect::<String>()
                            }
                        })
                        .collect(),
                };
                (range.from(), range.to(), Some(value.into()))
            });
        self.apply(id, transaction, None)
    }

    fn goto_syntax_object(
        &mut self,
        id: u64,
        object: SyntaxObject,
        direction: Direction,
        count: usize,
    ) -> Option<String> {
        let view = self.views.get_mut(&id).unwrap();
        let selection = self
            .language
            .as_mut()
            .context(SYNTAX_UNAVAILABLE)
            .and_then(|language| {
                language.move_to_text_object(
                    &self.rope,
                    &view.selection,
                    object,
                    direction,
                    count,
                    view.mode == TextMode::Select,
                )
            });
        match selection {
            Ok(selection) => {
                view.select_if_changed(selection, ScrollIntent::Jump);
                None
            }
            Err(error) => Some(format!("{error:#}")),
        }
    }

    fn match_brackets(&mut self, id: u64) {
        let slice = self.rope.slice(..);
        let view = self.views.get_mut(&id).unwrap();
        let extend = view.mode == TextMode::Select;
        view.selection = view
            .selection
            .clone()
            .transform(|range| {
                helix_core::match_brackets::find_matching_bracket_plaintext(
                    slice,
                    range.cursor(slice),
                )
                .map_or(range, |pos| range.put_cursor(slice, pos, extend))
            })
            .ensure_invariants(slice);
    }

    fn enter_insert_mode(&mut self, id: u64, command: TextCommand) -> Result<()> {
        let slice = self.rope.slice(..);
        let selection = self.views[&id].selection.clone().transform(|range| {
            let cursor = range.cursor(slice);
            let row = slice.char_to_line(cursor);
            let pos = match command {
                TextCommand::Insert => range.from(),
                TextCommand::Append => range.to(),
                TextCommand::InsertLineStart => {
                    slice.line_to_char(row)
                        + slice
                            .line(row)
                            .chars()
                            .take_while(|c| c.is_whitespace() && *c != '\n' && *c != '\r')
                            .count()
                }
                _ => self.line_end(row),
            };

            Range::point(pos)
        });
        let view = &self.views[&id];
        if let Some(excerpts) = &view.editable_excerpts {
            excerpts.check_selection(slice, &view.selection)?;
            excerpts.check_selection(slice, &selection)?;
        }
        self.begin_group(id);
        let view = self.views.get_mut(&id).unwrap();
        view.selection = selection;
        view.mode = TextMode::Insert;
        Ok(())
    }

    fn add_newlines(&mut self, id: u64, command: TextCommand, count: usize) -> Result<()> {
        let slice = self.rope.slice(..);
        let newlines = self.line_ending.as_str().repeat(count);
        let changes = self.views[&id].selection.iter().map(|range| {
            let (first, last) = range.line_range(slice);
            let line = if command == TextCommand::AddNewlineAbove {
                first
            } else {
                last + 1
            };
            let pos = slice.line_to_char(line);
            (pos, pos, Some(newlines.as_str().into()))
        });
        let transaction = Transaction::change(&self.rope, changes);
        self.apply(id, transaction, None)
    }

    fn delete_or_change(
        &mut self,
        id: u64,
        command: TextCommand,
        register: char,
        count: usize,
    ) -> Result<Option<String>> {
        let changing = matches!(
            command,
            TextCommand::Change | TextCommand::ChangeWithoutYank
        );
        let slice = self.rope.slice(..);
        let whole_lines = changing
            && self.views[&id].selection.iter().all(|range| {
                let (first, last) = range.line_range(slice);
                range.slice(slice).len_lines() >= 2
                    && range.from() == slice.line_to_char(first)
                    && range.to() == slice.line_to_char((last + 1).min(slice.len_lines()))
            });
        let transaction = self.replacement(self.views[&id].selection.clone(), &[String::new()]);
        let clipboard = self.apply_with(id, transaction, None, |buffer| {
            let clipboard = if matches!(command, TextCommand::Delete | TextCommand::Change) {
                buffer.yank(id, register)?
            } else {
                None
            };
            if changing {
                buffer.views.get_mut(&id).unwrap().mode = TextMode::Insert;
            }
            Ok(clipboard)
        })?;
        if whole_lines {
            self.open_lines(id, true, count)?;
        }

        Ok(clipboard)
    }

    fn paste_from_register(
        &mut self,
        id: u64,
        command: TextCommand,
        register: char,
        count: usize,
    ) -> Result<()> {
        if let Some(values) = self
            .read_register(id, register)
            .filter(|values| !values.is_empty())
        {
            let values = values
                .into_iter()
                .map(|text| text.repeat(count))
                .collect::<Vec<_>>();

            if command == TextCommand::ReplaceWithYank {
                let transaction = Transaction::change(
                    &self.rope,
                    self.views[&id]
                        .selection
                        .iter()
                        .enumerate()
                        .map(|(index, range)| {
                            (
                                range.from(),
                                range.to(),
                                Some(values[index.min(values.len() - 1)].as_str().into()),
                            )
                        }),
                );
                self.apply(id, transaction, None)?;
            } else {
                let transaction =
                    self.paste_transaction(id, &values, command == TextCommand::PasteBefore);
                self.apply(id, transaction, None)?;
            }
        }
        Ok(())
    }

    fn undo_or_redo(&mut self, id: u64, command: TextCommand, count: usize) -> Result<()> {
        if self.views[&id].editable_excerpts.is_some() {
            let direction = if command == TextCommand::Undo {
                ProjectHistoryDirection::Undo
            } else {
                ProjectHistoryDirection::Redo
            };
            let (_, project) = self.excerpt_history_plan(id, direction, count)?;
            anyhow::ensure!(
                project.is_none(),
                "Undo or redo this project edit from its own results page."
            );
        }
        self.commit_group();

        for _ in 0..count {
            let transaction = if command == TextCommand::Undo {
                self.history.undo()
            } else {
                self.history.redo()
            }
            .cloned();

            if let Some(transaction) = transaction {
                if let Some(steps) = &mut self.recorded_changes {
                    let action = if command == TextCommand::Undo {
                        zess_protocol::document::DocumentHistoryAction::Undo
                    } else {
                        zess_protocol::document::DocumentHistoryAction::Redo
                    };
                    steps.push(document::RecordedStep::History(action));
                }
                self.apply_without_history(Some(id), &transaction, None);
            } else {
                break;
            }
        }
        Ok(())
    }

    fn start_regex_prompt(
        &mut self,
        id: u64,
        command: TextCommand,
        selected_register: Option<char>,
    ) -> TextPromptKind {
        let kind = match command {
            TextCommand::SelectRegex => TextPromptKind::Select,
            TextCommand::SplitRegex => TextPromptKind::Split,
            TextCommand::SearchForward => TextPromptKind::SearchForward,
            _ => TextPromptKind::SearchBackward,
        };
        let view = self.views.get_mut(&id).unwrap();
        view.pending = PendingInput::Regex {
            kind,
            origin: view.position(self.rope.slice(..)),
            input: String::new(),
        };
        view.prompt_register = selected_register.unwrap_or('/');
        kind
    }

    fn repeat_search(
        &mut self,
        id: u64,
        command: TextCommand,
        selected_register: Option<char>,
        count: usize,
    ) -> Result<()> {
        let register =
            selected_register.unwrap_or_else(|| *self.registers.search_register.lock().unwrap());
        let pattern = self
            .read_register(id, register)
            .and_then(|values| values.into_iter().next())
            .unwrap_or_default();

        if !pattern.is_empty() {
            let regex = self.build_regex(&pattern)?;
            for _ in 0..count {
                self.regex_selection(
                    id,
                    if command == TextCommand::SearchNext {
                        TextPromptKind::SearchForward
                    } else {
                        TextPromptKind::SearchBackward
                    },
                    &regex,
                    Movement::Move,
                )?;
            }
        }

        Ok(())
    }

    fn copy_selection_down(&mut self, id: u64, count: usize) {
        let slice = self.rope.slice(..);
        let selection = self.views[&id].selection.clone();
        let mut ranges = SmallVec::with_capacity(selection.len() * (count + 1));
        let format = TextFormat::default();
        let annotations = TextAnnotations::default();
        let mut primary = selection.primary_index();

        let column_at = |pos| {
            visual_offset_from_block(
                slice,
                slice.line_to_char(slice.char_to_line(pos)),
                pos,
                &format,
                &annotations,
            )
            .0
            .col
        };
        let position_at = |row, column| {
            char_idx_at_visual_offset(
                slice,
                slice.line_to_char(row),
                0,
                column,
                &format,
                &annotations,
            )
            .0
        };

        ranges.extend_from_slice(selection.ranges());

        for (index, range) in selection.iter().enumerate() {
            let head = range.cursor(slice);
            let anchor = if range.anchor > range.head {
                prev_grapheme_boundary(slice, range.anchor)
            } else {
                range.anchor
            };
            let head_row = slice.char_to_line(head);
            let anchor_row = slice.char_to_line(anchor);
            let height = head_row.abs_diff(anchor_row) + 1;
            let head_column = column_at(head);
            let anchor_column = column_at(anchor);
            let mut copied = 0;

            for offset in 1.. {
                let target_head_row = head_row + offset * height;
                let target_anchor_row = anchor_row + offset * height;

                if target_head_row >= slice.len_lines() || target_anchor_row >= slice.len_lines() {
                    break;
                }

                let head = position_at(target_head_row, head_column);
                let anchor = position_at(target_anchor_row, anchor_column);

                if column_at(head) != head_column || column_at(anchor) != anchor_column {
                    continue;
                }

                if index == selection.primary_index() {
                    primary = ranges.len();
                }

                ranges.push(Range::point(anchor).put_cursor(slice, head, true));
                copied += 1;

                if copied == count {
                    break;
                }
            }
        }

        self.views.get_mut(&id).unwrap().selection =
            Selection::new(ranges, primary).ensure_invariants(slice);
    }

    fn apply_insert_command(&mut self, id: u64, command: TextCommand) -> Result<()> {
        match command {
            TextCommand::DeleteBackward | TextCommand::DeleteForward => {
                let selection = self.views[&id].selection.clone();
                let slice = self.rope.slice(..);
                let transaction = Transaction::delete(
                    &self.rope,
                    selection.iter().map(|range| {
                        if command == TextCommand::DeleteBackward {
                            (prev_grapheme_boundary(slice, range.head), range.head)
                        } else {
                            (range.head, next_grapheme_boundary(slice, range.head))
                        }
                    }),
                );

                self.apply(id, transaction, None)?;
            }
            TextCommand::InsertNewline => {
                let line_ending = self.line_ending.as_str();
                let selection = self.views[&id].selection.clone();
                let values = selection
                    .iter()
                    .map(|range| {
                        let prefix = self
                            .newline_comment_prefix(range.from())
                            .unwrap_or_else(|| self.newline_indentation(range.head));
                        format!("{line_ending}{prefix}")
                    })
                    .collect::<Vec<_>>();

                self.replace_selections(id, &values)?;
            }
            TextCommand::InsertTab => {
                self.replace_selections(id, &[self.indentation().0.as_str().into()])?;
            }
            _ => unreachable!("only insert-mode editing commands should be applied here"),
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The dispatch keeps each command next to the count, register, and text effect it consumes or produces."
    )]
    fn apply_command(
        &mut self,
        id: u64,
        command: TextCommand,
        explicit_count: Option<usize>,
        selected_register: Option<char>,
        source_distance: &dyn Fn(usize, usize) -> usize,
    ) -> Result<TextEffect> {
        let count = explicit_count.unwrap_or(1);
        let register = selected_register.unwrap_or('"');
        let mut effect = TextEffect::default();

        match command {
            TextCommand::ToggleComments
            | TextCommand::ToggleLineComments
            | TextCommand::ToggleBlockComments => self.toggle_comments(id, command)?,
            TextCommand::SelectMode => {
                let view = self.views.get_mut(&id).unwrap();

                view.mode = if view.mode == TextMode::Select {
                    TextMode::Normal
                } else {
                    TextMode::Select
                };
            }
            TextCommand::GotoWord => self.start_word_jump(id),
            TextCommand::MoveLeft
            | TextCommand::MoveDown
            | TextCommand::MoveUp
            | TextCommand::MoveRight
            | TextCommand::MoveWordStartForward
            | TextCommand::MoveWordStartBackward
            | TextCommand::MoveWordEndForward
            | TextCommand::MoveLongWordStartForward
            | TextCommand::MoveLongWordStartBackward
            | TextCommand::MoveLongWordEndForward
            | TextCommand::GotoNextParagraph
            | TextCommand::GotoPreviousParagraph
            | TextCommand::GotoLineStart
            | TextCommand::GotoFirstNonwhitespace
            | TextCommand::GotoLineEnd
            | TextCommand::PageHalfUp
            | TextCommand::PageHalfDown => self.move_selection(id, command, count, source_distance),
            TextCommand::GotoFileStart | TextCommand::GotoFileEnd => {
                effect.jumped = self.goto_file_boundary(id, command, explicit_count);
            }
            TextCommand::SelectLines | TextCommand::ExtendLines => {
                self.select_lines(id, count, command == TextCommand::ExtendLines);
            }
            TextCommand::SelectLinesAbove => self.select_lines_above(id, count),
            TextCommand::Join | TextCommand::JoinSelectSpace => {
                self.join_lines(id, command == TextCommand::JoinSelectSpace)?;
            }
            TextCommand::Indent | TextCommand::Unindent => {
                self.change_indentation(id, command, count)?;
            }
            TextCommand::SwitchCase | TextCommand::Lowercase | TextCommand::Uppercase => {
                self.change_case(id, command)?;
            }
            TextCommand::FlipSelections => {
                let view = self.views.get_mut(&id).unwrap();
                view.selection = view.selection.clone().transform(|range| range.flip());
            }
            TextCommand::SplitLines => {
                let view = self.views.get_mut(&id).unwrap();
                view.selection =
                    helix_core::selection::split_on_newline(self.rope.slice(..), &view.selection);
            }
            TextCommand::MergeSelections => {
                let view = self.views.get_mut(&id).unwrap();
                view.selection = view.selection.clone().merge_ranges();
            }
            TextCommand::ExpandSelection => {
                if let Some(syntax) = self
                    .language
                    .as_mut()
                    .and_then(|language| language.syntax_for_command(&self.rope))
                {
                    let slice = self.rope.slice(..);
                    let view = self.views.get_mut(&id).unwrap();
                    view.selection =
                        helix_core::object::expand_selection(syntax, slice, view.selection.clone())
                            .ensure_invariants(slice);
                }
            }
            TextCommand::GotoSyntaxObject(object, direction) => {
                effect.message = self.goto_syntax_object(id, object, direction, count);
            }
            TextCommand::MatchBrackets => self.match_brackets(id),
            TextCommand::Insert
            | TextCommand::Append
            | TextCommand::InsertLineStart
            | TextCommand::AppendLineEnd => self.enter_insert_mode(id, command)?,
            TextCommand::OpenBelow | TextCommand::OpenAbove => {
                self.open_lines(id, command == TextCommand::OpenAbove, count)?;
            }
            TextCommand::AddNewlineAbove | TextCommand::AddNewlineBelow => {
                self.add_newlines(id, command, count)?;
            }
            TextCommand::Delete
            | TextCommand::Change
            | TextCommand::DeleteWithoutYank
            | TextCommand::ChangeWithoutYank => {
                effect.clipboard = self.delete_or_change(id, command, register, count)?;
            }
            TextCommand::Yank => {
                effect.clipboard = self.yank(id, register)?;
                effect.message = Some(format!(
                    "yanked {} selection(s)",
                    self.views[&id].selection.len()
                ));
            }
            TextCommand::YankToClipboard => {
                effect.clipboard = Some(
                    self.views[&id]
                        .selection
                        .fragments(self.rope.slice(..))
                        .map(std::borrow::Cow::into_owned)
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                effect.message = Some("Clipboard write requested".into());
            }
            TextCommand::PasteAfter | TextCommand::PasteBefore | TextCommand::ReplaceWithYank => {
                self.paste_from_register(id, command, register, count)?;
            }
            TextCommand::Undo | TextCommand::Redo => self.undo_or_redo(id, command, count)?,
            TextCommand::RepeatInsert => {
                effect = self.repeat_insert(id, count)?;
            }
            TextCommand::SelectRegex
            | TextCommand::SplitRegex
            | TextCommand::SearchForward
            | TextCommand::SearchBackward => {
                effect.prompt = Some(self.start_regex_prompt(id, command, selected_register));
            }
            TextCommand::SearchNext | TextCommand::SearchPrevious => {
                let previous = self.views[&id].selection.clone();
                self.repeat_search(id, command, selected_register, count)?;
                effect.jumped = previous != self.views[&id].selection;
                if effect.jumped {
                    self.reveal_jump(id);
                }
            }
            TextCommand::CollapseSelection => {
                let slice = self.rope.slice(..);
                let view = self.views.get_mut(&id).unwrap();

                view.selection = view
                    .selection
                    .clone()
                    .cursors(slice)
                    .ensure_invariants(slice);
            }
            TextCommand::KeepPrimary => {
                let view = self.views.get_mut(&id).unwrap();

                view.selection = view.selection.clone().into_single();
            }
            TextCommand::SelectAll => {
                let view = self.views.get_mut(&id).unwrap();
                view.selection = if let Some(excerpts) = &view.editable_excerpts {
                    excerpts
                        .ranges()
                        .iter()
                        .map(|range| Range::new(range.start, range.end))
                        .collect()
                } else {
                    Selection::single(0, self.rope.len_chars())
                };
            }
            TextCommand::CopySelectionDown => self.copy_selection_down(id, count),
            TextCommand::Escape
            | TextCommand::Count0
            | TextCommand::Count1
            | TextCommand::Count2
            | TextCommand::Count3
            | TextCommand::Count4
            | TextCommand::Count5
            | TextCommand::Count6
            | TextCommand::Count7
            | TextCommand::Count8
            | TextCommand::Count9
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
            | TextCommand::DeleteBackward
            | TextCommand::DeleteForward
            | TextCommand::InsertNewline
            | TextCommand::InsertTab => unreachable!("text command is handled above"),
        }

        Ok(effect)
    }

    pub fn execute_with_vertical_distance(
        &mut self,
        id: u64,
        command: TextCommand,
        source_distance: &dyn Fn(usize, usize) -> usize,
    ) -> Result<TextEffect> {
        self.ensure_view(id);
        let view = &self.views[&id];
        view.check_visible_selection(self.rope.slice(..))?;
        let was_insert = view.mode == TextMode::Insert;
        let register = view.register;
        let effect = self
            .execute_command_with_distance(id, command, source_distance)
            .inspect_err(|_| {
                let view = self.views.get_mut(&id).unwrap();
                if view.editable_excerpts.is_some() && self.clipboard_input.is_none() {
                    view.register = register;
                }
            })?;
        if was_insert
            && effect.clipboard_read.is_none()
            && self.insert_playback == InsertPlayback::Idle
            && let InsertRecording::Recording(recording) =
                &mut self.views.get_mut(&id).unwrap().insert_recording
        {
            recording.events.push(InsertEvent::Command(command));
        }
        Ok(effect)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The command shares one view state while it records insert events, consumes counts and registers, and updates the mode and revision after execution."
    )]
    fn execute_command_with_distance(
        &mut self,
        id: u64,
        command: TextCommand,
        source_distance: &dyn Fn(usize, usize) -> usize,
    ) -> Result<TextEffect> {
        if !command.starts_jump()
            && !matches!(
                command,
                TextCommand::GotoWord | TextCommand::SelectRegex | TextCommand::SplitRegex
            )
        {
            self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Follow;
        }

        let old_version = self.version;
        let mut effect = TextEffect::default();
        let was_insert = self.views[&id].mode == TextMode::Insert;
        if command == TextCommand::Escape {
            self.set_text_mode(id, TextMode::Normal)?;

            return Ok(effect);
        }

        if let Some(digit) = command.count_digit() {
            self.push_command_count(id, digit);

            return Ok(effect);
        }

        if self.readonly && command.requires_write() {
            self.views.get_mut(&id).unwrap().register = None;
            self.views.get_mut(&id).unwrap().count = CommandCount::default();
            effect.message = Some("buffer is read-only".into());

            return Ok(effect);
        }

        let explicit_count = self.views[&id].count.value();
        let count = explicit_count.unwrap_or(1);
        let pending = command.pending_input();

        if !matches!(pending, PendingInput::None) {
            if !matches!(pending, PendingInput::Register) {
                self.views.get_mut(&id).unwrap().register = None;
            }
            self.views.get_mut(&id).unwrap().pending = pending;
            return Ok(effect);
        }

        self.views.get_mut(&id).unwrap().count = CommandCount::default();
        let selected_register = self.views.get_mut(&id).unwrap().register.take();
        let register = selected_register.unwrap_or('"');

        let read_register = if matches!(
            command,
            TextCommand::SearchNext | TextCommand::SearchPrevious
        ) {
            selected_register.unwrap_or_else(|| *self.registers.search_register.lock().unwrap())
        } else {
            register
        };
        if self.clipboard_input.is_none()
            && matches!(read_register, '+' | '*')
            && matches!(
                command,
                TextCommand::PasteAfter
                    | TextCommand::PasteBefore
                    | TextCommand::ReplaceWithYank
                    | TextCommand::SearchNext
                    | TextCommand::SearchPrevious
            )
        {
            static NEXT_CLIPBOARD_READ: AtomicU64 = AtomicU64::new(1);
            let request_id = NEXT_CLIPBOARD_READ.fetch_add(1, Ordering::Relaxed);
            self.views.get_mut(&id).unwrap().clipboard_read = Some(request_id);
            effect.clipboard_read = Some(ClipboardRead {
                id: request_id,
                register: read_register,
                command,
                count,
            });
            return Ok(effect);
        }

        if matches!(
            command,
            TextCommand::DeleteBackward
                | TextCommand::DeleteForward
                | TextCommand::InsertNewline
                | TextCommand::InsertTab
        ) {
            if self.views[&id].mode != TextMode::Insert {
                return Ok(effect);
            }

            self.apply_insert_command(id, command)?;

            self.refresh_cursors();
            effect.changed = old_version != self.version;

            return Ok(effect);
        }

        if self.views[&id].mode == TextMode::Insert
            && matches!(
                command,
                TextCommand::MoveLeft
                    | TextCommand::MoveRight
                    | TextCommand::MoveUp
                    | TextCommand::MoveDown
                    | TextCommand::MoveWordStartForward
                    | TextCommand::MoveWordStartBackward
                    | TextCommand::MoveWordEndForward
                    | TextCommand::MoveLongWordStartForward
                    | TextCommand::MoveLongWordStartBackward
                    | TextCommand::MoveLongWordEndForward
            )
        {
            self.commit_group();
        }

        let mut effect = self.with_visible_selection(id, |buffer| {
            buffer.apply_command(
                id,
                command,
                explicit_count,
                selected_register,
                source_distance,
            )
        })?;

        if register == '*' {
            effect.primary_clipboard = effect.clipboard.take();
        }
        if self.views[&id].mode == TextMode::Select
            && matches!(
                command,
                TextCommand::Delete
                    | TextCommand::DeleteWithoutYank
                    | TextCommand::Yank
                    | TextCommand::YankToClipboard
                    | TextCommand::PasteBefore
                    | TextCommand::PasteAfter
                    | TextCommand::ReplaceWithYank
                    | TextCommand::Indent
                    | TextCommand::Unindent
                    | TextCommand::SwitchCase
                    | TextCommand::Lowercase
                    | TextCommand::Uppercase
            )
        {
            self.views.get_mut(&id).unwrap().mode = TextMode::Normal;
        }

        if self.views[&id].mode != TextMode::Insert {
            self.commit_group();
        }

        if !was_insert
            && self.views[&id].mode == TextMode::Insert
            && self.insert_playback == InsertPlayback::Idle
        {
            self.views.get_mut(&id).unwrap().insert_recording =
                InsertRecording::Recording(InsertReplay {
                    command,
                    count,
                    register: selected_register,
                    events: Vec::new(),
                });
        }

        self.refresh_cursors();
        effect.changed = old_version != self.version;

        Ok(effect)
    }

    pub fn execute(&mut self, id: u64, command: TextCommand) -> Result<TextEffect> {
        self.execute_with_vertical_distance(id, command, &|_, count| count)
    }

    /// Executes a registered editing operation, returning an error for unknown command IDs.
    pub fn execute_command(&mut self, id: u64, command: &str) -> Result<TextEffect> {
        let command = TextCommand::parse(command)
            .with_context(|| format!("unknown text command: {command}"))?;
        self.execute(id, command)
    }

    fn insert_surround(&mut self, id: u64, open: &str, close: &str) -> Result<()> {
        let selection = &self.views[&id].selection;
        let mut changes = Vec::new();
        let mut ranges = SmallVec::new();
        let mut offset = 0;
        let inserted = open.chars().count() + close.chars().count();
        for range in selection {
            changes.push((range.from(), range.from(), Some(open.into())));
            changes.push((range.to(), range.to(), Some(close.into())));
            ranges.push(
                Range::new(range.from() + offset, range.to() + offset + inserted)
                    .with_direction(range.direction()),
            );
            offset += inserted;
        }
        let transaction = Transaction::change(&self.rope, changes.into_iter());
        let selection = Selection::new(ranges, selection.primary_index());
        self.apply(id, transaction, Some(selection))
    }

    fn replace_surround(&mut self, id: u64, positions: &[usize], delimiter: char) -> Result<()> {
        let (open, close) = helix_core::match_brackets::get_pair(delimiter);
        let mut changes = positions
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pair| [(pair[0], open), (pair[1], close)])
            .collect::<Vec<_>>();
        changes.sort_unstable_by_key(|(pos, _)| *pos);
        let transaction = Transaction::change(
            &self.rope,
            changes
                .into_iter()
                .map(|(pos, ch)| (pos, pos + 1, Some(ch.to_string().into()))),
        );
        self.apply(id, transaction, None)
    }

    fn apply_pending_input(
        &mut self,
        id: u64,
        pending: PendingInput,
        key: TextInput,
    ) -> Result<()> {
        let character = key.character();
        let count = self.views[&id].count.value().unwrap_or(1);

        self.views.get_mut(&id).unwrap().pending = PendingInput::None;
        if !matches!(pending, PendingInput::Register) {
            self.views.get_mut(&id).unwrap().count = CommandCount::default();
        }

        match pending {
            PendingInput::SurroundAdd if key == TextInput::Enter || character.is_some() => {
                let (open, close) = if key == TextInput::Enter {
                    let line_ending = self.line_ending.as_str();
                    (line_ending.to_owned(), line_ending.to_owned())
                } else {
                    let (open, close) = helix_core::match_brackets::get_pair(character.unwrap());
                    (open.to_string(), close.to_string())
                };
                self.insert_surround(id, &open, &close)?;
                self.views.get_mut(&id).unwrap().mode = TextMode::Normal;
            }
            PendingInput::SurroundReplace | PendingInput::SurroundDelete if character.is_some() => {
                let ch = character.unwrap();
                let positions = surround::get_surround_pos(
                    None,
                    self.rope.slice(..),
                    &self.views[&id].selection,
                    (ch != 'm').then_some(ch),
                    count,
                )
                .map_err(|error| anyhow!(error))
                .context("find surround pair for selection")?;
                if matches!(pending, PendingInput::SurroundReplace) {
                    let view = self.views.get_mut(&id).unwrap();
                    view.pending = PendingInput::SurroundReplaceWith(positions);
                } else {
                    let mut positions = positions;
                    positions.sort_unstable();
                    let transaction = Transaction::delete(
                        &self.rope,
                        positions.into_iter().map(|pos| (pos, pos + 1)),
                    );
                    self.apply(id, transaction, None)?;
                    self.views.get_mut(&id).unwrap().mode = TextMode::Normal;
                }
            }
            PendingInput::SurroundReplaceWith(positions) if character.is_some() => {
                self.replace_surround(id, &positions, character.unwrap())?;
                self.views.get_mut(&id).unwrap().mode = TextMode::Normal;
            }
            PendingInput::TextObject(object) => {
                if let Some(ch) = character {
                    let slice = self.rope.slice(..);
                    let selection = self.views[&id]
                        .selection
                        .clone()
                        .transform(|range| match ch {
                            'w' | 'W' => {
                                textobject::textobject_word(slice, range, object, count, ch == 'W')
                            }
                            'p' => textobject::textobject_paragraph(slice, range, object, count),
                            _ => textobject::textobject_pair_surround(
                                None, slice, range, object, ch, count,
                            ),
                        });

                    self.views.get_mut(&id).unwrap().selection = selection.ensure_invariants(slice);
                }
            }
            PendingInput::Find { direction, till } if character.is_some() => {
                self.find_character(id, direction, till, character.unwrap(), count);
            }
            PendingInput::ReplaceCharacter if !self.readonly => {
                let replacement = if key == TextInput::Enter {
                    Some(self.line_ending.as_str().to_owned())
                } else {
                    character.map(|ch| ch.to_string())
                };

                if let Some(replacement) = replacement {
                    let values = self.views[&id]
                        .selection
                        .iter()
                        .map(|range| {
                            replacement.repeat(
                                range
                                    .fragment(self.rope.slice(..))
                                    .graphemes(true)
                                    .count()
                                    .max(1),
                            )
                        })
                        .collect::<Vec<_>>();

                    self.replace_selections(id, &values)?;
                }
            }
            PendingInput::Register => {
                if let Some(ch) = character {
                    self.views.get_mut(&id).unwrap().register = Some(ch);
                }
            }
            _ => {}
        }

        Ok(())
    }

    pub(super) fn input_event(&mut self, id: u64, key: TextInput) -> Result<TextEffect> {
        self.ensure_view(id);

        self.views[&id].check_visible_selection(self.rope.slice(..))?;
        let old_version = self.version;
        let pending = self.views[&id].pending.clone();
        let mut effect = TextEffect::default();
        let character = key.character();

        if key == TextInput::Escape && !matches!(pending, PendingInput::None) {
            self.cancel_pending_command(id);
            return Ok(effect);
        }

        if let PendingInput::Regex {
            kind,
            mut input,
            origin,
        } = pending
        {
            if key == TextInput::Enter {
                effect = self.submit_prompt(id, kind, &input)?;
            } else {
                if key == TextInput::Backspace {
                    input.pop();
                } else if let Some(ch) = character {
                    input.push(ch);
                }
                self.views.get_mut(&id).unwrap().pending = PendingInput::Regex {
                    kind,
                    origin,
                    input: input.clone(),
                };
                self.preview_prompt(id, kind, &input)?;
            }
        } else if let PendingInput::GotoWord { words, first } = pending {
            let Some(ch) = character.filter(char::is_ascii_lowercase) else {
                self.cancel_pending_command(id);
                return Ok(effect);
            };
            let letter = ch as u8 - b'a';
            let index = usize::from(letter);
            if let Some(first) = first {
                let view = self.views.get_mut(&id).unwrap();
                if let Some(mut range) = words.get(usize::from(first) * 26 + index).copied() {
                    range = if view.mode == TextMode::Select {
                        let primary = view.selection.primary();
                        let anchor = if range.anchor < range.head {
                            range.anchor.min(primary.from())
                        } else {
                            range.anchor.max(primary.to())
                        };
                        Range::new(anchor, range.head)
                    } else {
                        range.with_direction(Direction::Forward)
                    };
                    let selection = Selection::single(range.anchor, range.head)
                        .ensure_invariants(self.rope.slice(..));
                    if let Some(excerpts) = &view.editable_excerpts {
                        excerpts.check_selection(self.rope.slice(..), &selection)?;
                    }
                    effect.jumped = view.select_if_changed(selection, ScrollIntent::Jump);
                }
            } else if index * 26 < words.len() {
                self.views.get_mut(&id).unwrap().pending = PendingInput::GotoWord {
                    words,
                    first: Some(letter),
                };
                return Ok(effect);
            }
            self.cancel_pending_command(id);
        } else if !matches!(pending, PendingInput::None) {
            self.with_visible_selection(id, |buffer| buffer.apply_pending_input(id, pending, key))?;
        } else if self.views[&id].mode == TextMode::Insert
            && !self.readonly
            && let Some(ch) = character
        {
            self.views.get_mut(&id).unwrap().scroll_intent = ScrollIntent::Follow;
            if ch == '}' && self.is_rust() {
                self.insert_closing_brace(id)?;
            } else {
                self.replace_selections(id, &[ch.to_string()])?;
            }
        }

        if self.views[&id].mode == TextMode::Insert
            && self.insert_playback == InsertPlayback::Idle
            && let InsertRecording::Recording(recording) =
                &mut self.views.get_mut(&id).unwrap().insert_recording
        {
            recording.events.push(InsertEvent::Input(key));
        }

        if self.views[&id].mode != TextMode::Insert {
            self.commit_group();
        }

        self.refresh_cursors();
        effect.changed = old_version != self.version;

        Ok(effect)
    }

    /// Consumes an operation argument or a literal character in insert mode.
    pub fn input_text(&mut self, id: u64, key: &str) -> Result<TextEffect> {
        self.input_event(id, TextInput::parse(key))
    }
}
