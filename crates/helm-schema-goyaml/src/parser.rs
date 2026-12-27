//! Token-by-token port of go-yaml v2.4.3's `parserc.go`.
//!
//! The original parser is Copyright 2006 Kirill Simonov and Copyright 2011-2016
//! Canonical Ltd, distributed under the MIT and Apache 2.0 licenses.

use std::collections::VecDeque;

use crate::types::{Error, ErrorKind, Event, EventKind, Mark, ScalarStyle, Token, TokenKind};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum State {
    #[default]
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentContent,
    DocumentEnd,
    BlockNode,
    BlockNodeOrIndentlessSequence,
    FlowNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    BlockSequenceAfterEntry(Mark),
    IndentlessSequenceEntry,
    IndentlessSequenceAfterEntry(Mark),
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingAfterKey(Mark),
    BlockMappingValue,
    BlockMappingAfterValue(Mark),
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceContent,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingAfterValue(Mark),
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingContent,
    FlowMappingAfterKey,
    FlowMappingValue,
    FlowMappingAfterValue,
    FlowMappingEmptyValue,
    End,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TagDirective {
    handle: String,
    prefix: String,
}

/// The grammar stack and lookahead of the pinned Go parser.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Parser {
    state: State,
    states: Vec<State>,
    marks: Vec<Mark>,
    tokens: VecDeque<Token>,
    tag_directives: Vec<TagDirective>,
    default_directives_applied: bool,
    version_directive: bool,
    directive_start: Option<Mark>,
    done: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TokenTag {
    StreamStart,
    StreamEnd,
    VersionDirective,
    TagDirective,
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowSequenceEnd,
    FlowMappingStart,
    FlowMappingEnd,
    BlockEntry,
    FlowEntry,
    Key,
    Value,
    Alias,
    Anchor,
    Tag,
    Scalar,
}

#[derive(Clone, Copy, Debug)]
struct TokenHead {
    tag: TokenTag,
    start: Mark,
    end: Mark,
}

impl TokenHead {
    #[inline]
    fn from_token(token: &Token) -> Self {
        let tag = match token.kind {
            TokenKind::StreamStart => TokenTag::StreamStart,
            TokenKind::StreamEnd => TokenTag::StreamEnd,
            TokenKind::VersionDirective(..) => TokenTag::VersionDirective,
            TokenKind::TagDirective(..) => TokenTag::TagDirective,
            TokenKind::DocumentStart => TokenTag::DocumentStart,
            TokenKind::DocumentEnd => TokenTag::DocumentEnd,
            TokenKind::BlockSequenceStart => TokenTag::BlockSequenceStart,
            TokenKind::BlockMappingStart => TokenTag::BlockMappingStart,
            TokenKind::BlockEnd => TokenTag::BlockEnd,
            TokenKind::FlowSequenceStart => TokenTag::FlowSequenceStart,
            TokenKind::FlowSequenceEnd => TokenTag::FlowSequenceEnd,
            TokenKind::FlowMappingStart => TokenTag::FlowMappingStart,
            TokenKind::FlowMappingEnd => TokenTag::FlowMappingEnd,
            TokenKind::BlockEntry => TokenTag::BlockEntry,
            TokenKind::FlowEntry => TokenTag::FlowEntry,
            TokenKind::Key => TokenTag::Key,
            TokenKind::Value => TokenTag::Value,
            TokenKind::Alias(_) => TokenTag::Alias,
            TokenKind::Anchor(_) => TokenTag::Anchor,
            TokenKind::Tag(..) => TokenTag::Tag,
            TokenKind::Scalar { .. } => TokenTag::Scalar,
        };
        Self {
            tag,
            start: token.start,
            end: token.end,
        }
    }
}

/// A parser merge key with write-only scalar and alias payloads removed.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ParserControl(Parser);

impl Parser {
    /// Supplies one token and appends all decidable events into `events`.
    ///
    /// Port of `parserc.go:62` (`yaml_parser_parse`).
    ///
    /// # Errors
    ///
    /// Returns the pinned parser's production and directive failures.
    pub(crate) fn push_into(&mut self, token: Token, events: &mut Vec<Event>) -> Result<(), Error> {
        if self.done {
            return Ok(());
        }
        self.tokens.push_back(token);
        self.drain_events_into(events)
    }

    /// Appends any remaining events after the scanner's stream-end token into `events`.
    ///
    /// Port of `parserc.go:62` (`yaml_parser_parse`).
    ///
    /// # Errors
    ///
    /// Returns a grammar failure if a buffered token cannot continue the production.
    pub(crate) fn finish_into(&mut self, events: &mut Vec<Event>) -> Result<(), Error> {
        self.drain_events_into(events)
    }

    /// Returns the suspended grammar state without write-only node content.
    ///
    /// Port of the state fields in `yamlh.go:583-593`.
    pub fn control(&self) -> ParserControl {
        let mut parser = self.clone();
        parser.state = control_state(parser.state);
        for state in &mut parser.states {
            *state = control_state(*state);
        }
        parser.marks.fill(Mark::default());
        parser.directive_start = parser.directive_start.map(|_| Mark::default());
        if parser.default_directives_applied && !parser.tag_directives.is_empty() {
            parser.tag_directives.retain(|directive| {
                !((directive.handle == "!" && directive.prefix == "!")
                    || (directive.handle == "!!" && directive.prefix == "tag:yaml.org,2002:"))
            });
        }
        for token in &mut parser.tokens {
            token.start = Mark::default();
            token.end = Mark::default();
            match &mut token.kind {
                TokenKind::Scalar { value, .. } | TokenKind::Alias(value) => value.clear(),
                TokenKind::Anchor(value) if !value.is_empty() => *value = "_".to_owned(),
                TokenKind::StreamStart
                | TokenKind::StreamEnd
                | TokenKind::VersionDirective(..)
                | TokenKind::TagDirective(..)
                | TokenKind::DocumentStart
                | TokenKind::DocumentEnd
                | TokenKind::BlockSequenceStart
                | TokenKind::BlockMappingStart
                | TokenKind::BlockEnd
                | TokenKind::FlowSequenceStart
                | TokenKind::FlowSequenceEnd
                | TokenKind::FlowMappingStart
                | TokenKind::FlowMappingEnd
                | TokenKind::BlockEntry
                | TokenKind::FlowEntry
                | TokenKind::Key
                | TokenKind::Value
                | TokenKind::Anchor(_)
                | TokenKind::Tag(..) => {}
            }
        }
        ParserControl(parser)
    }

    /// Port of `parserc.go:93` (`yaml_parser_state_machine`).
    fn drain_events_into(&mut self, events: &mut Vec<Event>) -> Result<(), Error> {
        while !self.done && !self.tokens.is_empty() {
            match self.next_event()? {
                Progress::Event(event) => {
                    if matches!(
                        event.kind,
                        EventKind::DocumentEnd { .. } | EventKind::StreamEnd
                    ) {
                        self.done = true;
                    }
                    events.push(event);
                }
                Progress::Continue => {}
                Progress::Wait => break,
            }
        }
        Ok(())
    }

    /// Port of `parserc.go:93-171` (`yaml_parser_state_machine`).
    fn next_event(&mut self) -> Result<Progress, Error> {
        let Some(front) = self.tokens.front() else {
            return Ok(Progress::Wait);
        };
        let token = TokenHead::from_token(front);
        match self.state {
            State::StreamStart => self.stream_start(token),
            State::ImplicitDocumentStart => self.document_start(token, true),
            State::DocumentStart => self.document_start(token, false),
            State::DocumentContent => self.document_content(token),
            State::DocumentEnd => Ok(self.document_end(token)),
            State::BlockNode => self.node(true, false),
            State::BlockNodeOrIndentlessSequence => self.node(true, true),
            State::FlowNode => self.node(false, false),
            State::BlockSequenceFirstEntry => {
                self.open_collection(token, State::BlockSequenceEntry);
                Ok(Progress::Continue)
            }
            State::BlockSequenceEntry => self.block_sequence_entry(token),
            State::BlockSequenceAfterEntry(mark) => {
                Ok(self.block_sequence_after_entry(token, mark))
            }
            State::IndentlessSequenceEntry => self.indentless_sequence_entry(token),
            State::IndentlessSequenceAfterEntry(mark) => {
                Ok(self.indentless_sequence_after_entry(token, mark))
            }
            State::BlockMappingFirstKey => {
                self.open_collection(token, State::BlockMappingKey);
                Ok(Progress::Continue)
            }
            State::BlockMappingKey => self.block_mapping_key(token),
            State::BlockMappingAfterKey(mark) => Ok(self.block_mapping_after_key(token, mark)),
            State::BlockMappingValue => Ok(self.block_mapping_value(token)),
            State::BlockMappingAfterValue(mark) => Ok(self.block_mapping_after_value(token, mark)),
            State::FlowSequenceFirstEntry => {
                self.open_collection(token, State::FlowSequenceContent);
                Ok(Progress::Continue)
            }
            State::FlowSequenceEntry => self.flow_sequence_entry(token),
            State::FlowSequenceContent => self.flow_sequence_content(token),
            State::FlowSequenceEntryMappingKey => Ok(self.flow_sequence_mapping_key(token)),
            State::FlowSequenceEntryMappingValue => Ok(self.flow_sequence_mapping_value(token)),
            State::FlowSequenceEntryMappingAfterValue(mark) => {
                Ok(self.flow_sequence_mapping_after_value(token, mark))
            }
            State::FlowSequenceEntryMappingEnd => {
                self.state = State::FlowSequenceEntry;
                Ok(Progress::Event(event(
                    EventKind::MappingEnd,
                    token.start,
                    token.start,
                )))
            }
            State::FlowMappingFirstKey => {
                self.open_collection(token, State::FlowMappingContent);
                Ok(Progress::Continue)
            }
            State::FlowMappingKey => self.flow_mapping_key(token),
            State::FlowMappingContent => self.flow_mapping_content(token),
            State::FlowMappingAfterKey => Ok(self.flow_mapping_after_key(token)),
            State::FlowMappingValue => Ok(self.flow_mapping_value(token)),
            State::FlowMappingAfterValue => Ok(self.flow_mapping_after_value(token)),
            State::FlowMappingEmptyValue => {
                self.state = State::FlowMappingKey;
                Ok(Progress::Event(empty_scalar(token.start)))
            }
            State::End => Ok(Progress::Wait),
        }
    }

    /// Port of `parserc.go:174` (`yaml_parser_parse_stream_start`).
    fn stream_start(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag != TokenTag::StreamStart {
            return Err(parser_error(
                "did not find expected <stream-start>",
                token.start,
                None,
            ));
        }
        self.tokens.pop_front();
        self.state = State::ImplicitDocumentStart;
        Ok(Progress::Event(event(
            EventKind::StreamStart,
            token.start,
            token.end,
        )))
    }

    /// Port of `parserc.go:198` (`yaml_parser_parse_document_start`).
    fn document_start(&mut self, token: TokenHead, implicit: bool) -> Result<Progress, Error> {
        if !implicit && token.tag == TokenTag::DocumentEnd {
            self.tokens.pop_front();
            return Ok(Progress::Continue);
        }
        if implicit
            && self.directive_start.is_none()
            && !matches!(
                token.tag,
                TokenTag::VersionDirective
                    | TokenTag::TagDirective
                    | TokenTag::DocumentStart
                    | TokenTag::StreamEnd
            )
        {
            self.default_directives();
            self.states.push(State::DocumentEnd);
            self.state = State::BlockNode;
            return Ok(Progress::Event(event(
                EventKind::DocumentStart { implicit: false },
                token.start,
                token.end,
            )));
        }
        if token.tag == TokenTag::StreamEnd && self.directive_start.is_none() {
            self.tokens.pop_front();
            self.state = State::End;
            return Ok(Progress::Event(event(
                EventKind::StreamEnd,
                token.start,
                token.end,
            )));
        }
        if matches!(
            token.tag,
            TokenTag::VersionDirective | TokenTag::TagDirective
        ) {
            return self.consume_directive(token);
        }
        self.default_directives();
        if token.tag != TokenTag::DocumentStart {
            return Err(parser_error(
                "did not find expected <document start>",
                token.start,
                None,
            ));
        }
        let start = self.directive_start.take().unwrap_or(token.start);
        self.states.push(State::DocumentEnd);
        self.state = State::DocumentContent;
        self.tokens.pop_front();
        Ok(Progress::Event(event(
            EventKind::DocumentStart { implicit: false },
            start,
            token.end,
        )))
    }

    fn consume_directive(&mut self, token: TokenHead) -> Result<Progress, Error> {
        self.directive_start.get_or_insert(token.start);
        if token.tag == TokenTag::VersionDirective {
            if self.version_directive {
                return Err(parser_error(
                    "found duplicate %YAML directive",
                    token.start,
                    None,
                ));
            }
            let Some(Token {
                kind: TokenKind::VersionDirective(major, minor),
                ..
            }) = self.tokens.front()
            else {
                return Ok(Progress::Wait);
            };
            if *major != 1 || *minor != 1 {
                return Err(parser_error(
                    "found incompatible YAML document",
                    token.start,
                    None,
                ));
            }
            self.version_directive = true;
            self.tokens.pop_front();
            return Ok(Progress::Continue);
        }
        let duplicate = match self.tokens.front() {
            Some(Token {
                kind: TokenKind::TagDirective(handle, _),
                ..
            }) => self
                .tag_directives
                .iter()
                .any(|entry| entry.handle == *handle),
            _ => return Ok(Progress::Wait),
        };
        if duplicate {
            return Err(parser_error(
                "found duplicate %TAG directive",
                token.start,
                None,
            ));
        }
        if let Some(Token {
            kind: TokenKind::TagDirective(handle, prefix),
            ..
        }) = self.tokens.pop_front()
        {
            self.tag_directives.push(TagDirective { handle, prefix });
        }
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:282` (`yaml_parser_parse_document_content`).
    fn document_content(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if matches!(
            token.tag,
            TokenTag::VersionDirective
                | TokenTag::TagDirective
                | TokenTag::DocumentStart
                | TokenTag::DocumentEnd
                | TokenTag::StreamEnd
        ) {
            self.return_state(token.start)?;
            return Ok(Progress::Event(empty_scalar(token.start)));
        }
        self.state = State::BlockNode;
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:305` (`yaml_parser_parse_document_end`).
    fn document_end(&mut self, token: TokenHead) -> Progress {
        let implicit = token.tag != TokenTag::DocumentEnd;
        let end = if implicit { token.start } else { token.end };
        if !implicit {
            self.tokens.pop_front();
        }
        self.tag_directives.clear();
        self.default_directives_applied = false;
        self.state = State::DocumentStart;
        Progress::Event(event(EventKind::DocumentEnd { implicit }, token.start, end))
    }

    /// Port of `parserc.go:359-576` (`yaml_parser_parse_node`).
    #[expect(
        clippy::too_many_lines,
        reason = "preserves Go's ordered node alternatives and their shared anchor, tag and token-consumption registers"
    )]
    fn node(&mut self, block: bool, indentless: bool) -> Result<Progress, Error> {
        let Some(first) = self.tokens.front() else {
            return Ok(Progress::Wait);
        };
        if matches!(first.kind, TokenKind::Alias(_)) {
            let Some(Token {
                kind: TokenKind::Alias(anchor),
                start,
                end,
            }) = self.tokens.pop_front()
            else {
                return Ok(Progress::Wait);
            };
            self.return_state(start)?;
            return Ok(Progress::Event(event(EventKind::Alias(anchor), start, end)));
        }
        let start = first.start;
        if !matches!(first.kind, TokenKind::Anchor(_) | TokenKind::Tag(..)) {
            return self.plain_node(block, indentless, start);
        }
        let mut end = start;
        let mut anchor = String::new();
        let mut tag_parts = None;
        let mut consumed = 0;
        match &first.kind {
            TokenKind::Anchor(value) => {
                anchor.clone_from(value);
                end = first.end;
                consumed += 1;
                let Some(next) = self.tokens.get(consumed) else {
                    return Ok(Progress::Wait);
                };
                if let TokenKind::Tag(handle, suffix) = &next.kind {
                    tag_parts = Some(TagParts {
                        handle: handle.clone(),
                        suffix: suffix.clone(),
                        mark: next.start,
                    });
                    end = next.end;
                    consumed += 1;
                }
            }
            TokenKind::Tag(handle, suffix) => {
                tag_parts = Some(TagParts {
                    handle: handle.clone(),
                    suffix: suffix.clone(),
                    mark: first.start,
                });
                end = first.end;
                consumed += 1;
                let Some(next) = self.tokens.get(consumed) else {
                    return Ok(Progress::Wait);
                };
                if let TokenKind::Anchor(value) = &next.kind {
                    anchor.clone_from(value);
                    end = next.end;
                    consumed += 1;
                }
            }
            _ => {}
        }
        let Some(token) = self.tokens.get(consumed) else {
            return Ok(Progress::Wait);
        };
        let token_head = TokenHead::from_token(token);
        let scalar_style = match token.kind {
            TokenKind::Scalar { style, .. } => Some(style),
            _ => None,
        };
        let tag = self.resolve_tag(tag_parts, start)?;
        let implicit = tag.is_empty();
        let output = if indentless && token_head.tag == TokenTag::BlockEntry {
            self.state = State::IndentlessSequenceEntry;
            event(
                EventKind::SequenceStart {
                    anchor,
                    tag,
                    implicit,
                },
                start,
                token_head.end,
            )
        } else if let Some(style) = scalar_style {
            let plain_implicit = (tag.is_empty() && style == ScalarStyle::Plain) || tag == "!";
            self.return_state(start)?;
            self.tokens.drain(..consumed);
            let value = match self.tokens.pop_front() {
                Some(Token {
                    kind: TokenKind::Scalar { value, .. },
                    ..
                }) => value,
                _ => String::new(),
            };
            return Ok(Progress::Event(event(
                EventKind::Scalar {
                    anchor: anchor.into_boxed_str(),
                    tag: tag.into_boxed_str(),
                    value,
                    style,
                    implicit: plain_implicit,
                },
                start,
                token_head.end,
            )));
        } else {
            match token_head.tag {
                TokenTag::FlowSequenceStart => {
                    self.state = State::FlowSequenceFirstEntry;
                    event(
                        EventKind::SequenceStart {
                            anchor,
                            tag,
                            implicit,
                        },
                        start,
                        token_head.end,
                    )
                }
                TokenTag::FlowMappingStart => {
                    self.state = State::FlowMappingFirstKey;
                    event(
                        EventKind::MappingStart {
                            anchor,
                            tag,
                            implicit,
                        },
                        start,
                        token_head.end,
                    )
                }
                TokenTag::BlockSequenceStart if block => {
                    self.state = State::BlockSequenceFirstEntry;
                    event(
                        EventKind::SequenceStart {
                            anchor,
                            tag,
                            implicit,
                        },
                        start,
                        token_head.end,
                    )
                }
                TokenTag::BlockMappingStart if block => {
                    self.state = State::BlockMappingFirstKey;
                    event(
                        EventKind::MappingStart {
                            anchor,
                            tag,
                            implicit,
                        },
                        start,
                        token_head.end,
                    )
                }
                _ => {
                    if anchor.is_empty() && tag.is_empty() {
                        return Err(parser_error(
                            "did not find expected node content",
                            token_head.start,
                            Some(start),
                        ));
                    }
                    self.return_state(start)?;
                    event(
                        EventKind::Scalar {
                            anchor: anchor.into_boxed_str(),
                            tag: tag.into_boxed_str(),
                            value: String::new(),
                            style: ScalarStyle::Plain,
                            implicit,
                        },
                        start,
                        end,
                    )
                }
            }
        };
        self.tokens.drain(..consumed);
        Ok(Progress::Event(output))
    }

    /// Fast path of [`Self::node`] when the node has neither anchor nor tag.
    fn plain_node(
        &mut self,
        block: bool,
        indentless: bool,
        start: Mark,
    ) -> Result<Progress, Error> {
        let Some(first) = self.tokens.front() else {
            return Ok(Progress::Wait);
        };
        let end = first.end;
        if indentless && first.kind == TokenKind::BlockEntry {
            self.state = State::IndentlessSequenceEntry;
            return Ok(Progress::Event(event(
                EventKind::SequenceStart {
                    anchor: String::new(),
                    tag: String::new(),
                    implicit: true,
                },
                start,
                end,
            )));
        }
        match first.kind {
            TokenKind::Scalar { style, .. } => {
                self.return_state(start)?;
                let value = match self.tokens.pop_front() {
                    Some(Token {
                        kind: TokenKind::Scalar { value, .. },
                        ..
                    }) => value,
                    _ => String::new(),
                };
                Ok(Progress::Event(event(
                    EventKind::Scalar {
                        anchor: Box::default(),
                        tag: Box::default(),
                        value,
                        style,
                        implicit: style == ScalarStyle::Plain,
                    },
                    start,
                    end,
                )))
            }
            TokenKind::FlowSequenceStart => {
                self.state = State::FlowSequenceFirstEntry;
                Ok(Progress::Event(event(
                    EventKind::SequenceStart {
                        anchor: String::new(),
                        tag: String::new(),
                        implicit: true,
                    },
                    start,
                    end,
                )))
            }
            TokenKind::FlowMappingStart => {
                self.state = State::FlowMappingFirstKey;
                Ok(Progress::Event(event(
                    EventKind::MappingStart {
                        anchor: String::new(),
                        tag: String::new(),
                        implicit: true,
                    },
                    start,
                    end,
                )))
            }
            TokenKind::BlockSequenceStart if block => {
                self.state = State::BlockSequenceFirstEntry;
                Ok(Progress::Event(event(
                    EventKind::SequenceStart {
                        anchor: String::new(),
                        tag: String::new(),
                        implicit: true,
                    },
                    start,
                    end,
                )))
            }
            TokenKind::BlockMappingStart if block => {
                self.state = State::BlockMappingFirstKey;
                Ok(Progress::Event(event(
                    EventKind::MappingStart {
                        anchor: String::new(),
                        tag: String::new(),
                        implicit: true,
                    },
                    start,
                    end,
                )))
            }
            _ => Err(parser_error(
                "did not find expected node content",
                start,
                Some(start),
            )),
        }
    }

    /// Port of `parserc.go:359` (`yaml_parser_parse_node`, tag resolution).
    fn resolve_tag(&self, parts: Option<TagParts>, start: Mark) -> Result<String, Error> {
        let Some(TagParts {
            handle,
            suffix,
            mark,
        }) = parts
        else {
            return Ok(String::new());
        };
        if handle.is_empty() {
            return Ok(suffix);
        }
        if let Some(directive) = self
            .tag_directives
            .iter()
            .find(|directive| directive.handle == handle)
        {
            return Ok(format!("{}{suffix}", directive.prefix));
        }
        if self.default_directives_applied {
            match handle.as_str() {
                "!" => return Ok(format!("!{suffix}")),
                "!!" => return Ok(format!("tag:yaml.org,2002:{suffix}")),
                _ => {}
            }
        }
        Err(parser_error(
            "found undefined tag handle",
            mark,
            Some(start),
        ))
    }

    /// Port of `parserc.go:579` (`yaml_parser_parse_block_sequence_entry`).
    fn block_sequence_entry(&mut self, token: TokenHead) -> Result<Progress, Error> {
        match token.tag {
            TokenTag::BlockEntry => {
                self.tokens.pop_front();
                self.state = State::BlockSequenceAfterEntry(token.end);
                Ok(Progress::Continue)
            }
            TokenTag::BlockEnd => self.close_collection(token, EventKind::SequenceEnd),
            TokenTag::StreamStart
            | TokenTag::StreamEnd
            | TokenTag::VersionDirective
            | TokenTag::TagDirective
            | TokenTag::DocumentStart
            | TokenTag::DocumentEnd
            | TokenTag::BlockSequenceStart
            | TokenTag::BlockMappingStart
            | TokenTag::FlowSequenceStart
            | TokenTag::FlowSequenceEnd
            | TokenTag::FlowMappingStart
            | TokenTag::FlowMappingEnd
            | TokenTag::FlowEntry
            | TokenTag::Key
            | TokenTag::Value
            | TokenTag::Alias
            | TokenTag::Anchor
            | TokenTag::Tag
            | TokenTag::Scalar => Err(parser_error(
                "did not find expected '-' indicator",
                token.start,
                self.marks.last().copied(),
            )),
        }
    }

    /// Port of `parserc.go:579` (`yaml_parser_parse_block_sequence_entry`).
    fn block_sequence_after_entry(&mut self, token: TokenHead, mark: Mark) -> Progress {
        if matches!(token.tag, TokenTag::BlockEntry | TokenTag::BlockEnd) {
            self.state = State::BlockSequenceEntry;
            return Progress::Event(empty_scalar(mark));
        }
        self.states.push(State::BlockSequenceEntry);
        self.state = State::BlockNode;
        Progress::Continue
    }

    /// Port of `parserc.go:631` (`yaml_parser_parse_indentless_sequence_entry`).
    fn indentless_sequence_entry(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::BlockEntry {
            self.tokens.pop_front();
            self.state = State::IndentlessSequenceAfterEntry(token.end);
            return Ok(Progress::Continue);
        }
        self.return_state(token.start)?;
        Ok(Progress::Event(event(
            EventKind::SequenceEnd,
            token.start,
            token.start,
        )))
    }

    /// Port of `parserc.go:631` (`yaml_parser_parse_indentless_sequence_entry`).
    fn indentless_sequence_after_entry(&mut self, token: TokenHead, mark: Mark) -> Progress {
        if matches!(
            token.tag,
            TokenTag::BlockEntry | TokenTag::Key | TokenTag::Value | TokenTag::BlockEnd
        ) {
            self.state = State::IndentlessSequenceEntry;
            return Progress::Event(empty_scalar(mark));
        }
        self.states.push(State::IndentlessSequenceEntry);
        self.state = State::BlockNode;
        Progress::Continue
    }

    /// Port of `parserc.go:675` (`yaml_parser_parse_block_mapping_key`).
    fn block_mapping_key(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::Key {
            self.tokens.pop_front();
            self.state = State::BlockMappingAfterKey(token.end);
            return Ok(Progress::Continue);
        }
        if token.tag == TokenTag::BlockEnd {
            return self.close_collection(token, EventKind::MappingEnd);
        }
        Err(parser_error(
            "did not find expected key",
            token.start,
            self.marks.last().copied(),
        ))
    }

    /// Port of `parserc.go:675` (`yaml_parser_parse_block_mapping_key`).
    fn block_mapping_after_key(&mut self, token: TokenHead, mark: Mark) -> Progress {
        if matches!(
            token.tag,
            TokenTag::Key | TokenTag::Value | TokenTag::BlockEnd
        ) {
            self.state = State::BlockMappingValue;
            return Progress::Event(empty_scalar(mark));
        }
        self.states.push(State::BlockMappingValue);
        self.state = State::BlockNodeOrIndentlessSequence;
        Progress::Continue
    }

    /// Port of `parserc.go:733` (`yaml_parser_parse_block_mapping_value`).
    fn block_mapping_value(&mut self, token: TokenHead) -> Progress {
        if token.tag == TokenTag::Value {
            self.tokens.pop_front();
            self.state = State::BlockMappingAfterValue(token.end);
            return Progress::Continue;
        }
        self.state = State::BlockMappingKey;
        Progress::Event(empty_scalar(token.start))
    }

    /// Port of `parserc.go:733` (`yaml_parser_parse_block_mapping_value`).
    fn block_mapping_after_value(&mut self, token: TokenHead, mark: Mark) -> Progress {
        if matches!(
            token.tag,
            TokenTag::Key | TokenTag::Value | TokenTag::BlockEnd
        ) {
            self.state = State::BlockMappingKey;
            return Progress::Event(empty_scalar(mark));
        }
        self.states.push(State::BlockMappingKey);
        self.state = State::BlockNodeOrIndentlessSequence;
        Progress::Continue
    }

    /// Port of `parserc.go:770` (`yaml_parser_parse_flow_sequence_entry`).
    fn flow_sequence_entry(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::FlowSequenceEnd {
            return self.close_collection(token, EventKind::SequenceEnd);
        }
        if token.tag != TokenTag::FlowEntry {
            return Err(parser_error(
                "did not find expected ',' or ']'",
                token.start,
                self.marks.last().copied(),
            ));
        }
        self.tokens.pop_front();
        self.state = State::FlowSequenceContent;
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:770` (`yaml_parser_parse_flow_sequence_entry`).
    fn flow_sequence_content(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::Key {
            self.state = State::FlowSequenceEntryMappingKey;
            self.tokens.pop_front();
            return Ok(Progress::Event(event(
                EventKind::MappingStart {
                    anchor: String::new(),
                    tag: String::new(),
                    implicit: true,
                },
                token.start,
                token.end,
            )));
        }
        if token.tag == TokenTag::FlowSequenceEnd {
            return self.close_collection(token, EventKind::SequenceEnd);
        }
        self.states.push(State::FlowSequenceEntry);
        self.state = State::FlowNode;
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:833` (`yaml_parser_parse_flow_sequence_entry_mapping_key`).
    fn flow_sequence_mapping_key(&mut self, token: TokenHead) -> Progress {
        if !matches!(
            token.tag,
            TokenTag::Value | TokenTag::FlowEntry | TokenTag::FlowSequenceEnd
        ) {
            self.states.push(State::FlowSequenceEntryMappingValue);
            self.state = State::FlowNode;
            return Progress::Continue;
        }
        self.tokens.pop_front();
        self.state = State::FlowSequenceEntryMappingValue;
        Progress::Event(empty_scalar(token.end))
    }

    /// Port of `parserc.go:854` (`yaml_parser_parse_flow_sequence_entry_mapping_value`).
    fn flow_sequence_mapping_value(&mut self, token: TokenHead) -> Progress {
        if token.tag == TokenTag::Value {
            self.tokens.pop_front();
            self.state = State::FlowSequenceEntryMappingAfterValue(token.start);
            return Progress::Continue;
        }
        self.state = State::FlowSequenceEntryMappingEnd;
        Progress::Event(empty_scalar(token.start))
    }

    /// Port of `parserc.go:854` (`yaml_parser_parse_flow_sequence_entry_mapping_value`).
    fn flow_sequence_mapping_after_value(&mut self, token: TokenHead, mark: Mark) -> Progress {
        if matches!(token.tag, TokenTag::FlowEntry | TokenTag::FlowSequenceEnd) {
            self.state = State::FlowSequenceEntryMappingEnd;
            return Progress::Event(empty_scalar(mark));
        }
        self.states.push(State::FlowSequenceEntryMappingEnd);
        self.state = State::FlowNode;
        Progress::Continue
    }

    /// Port of `parserc.go:904` (`yaml_parser_parse_flow_mapping_key`).
    fn flow_mapping_key(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::FlowMappingEnd {
            return self.close_collection(token, EventKind::MappingEnd);
        }
        if token.tag != TokenTag::FlowEntry {
            return Err(parser_error(
                "did not find expected ',' or '}'",
                token.start,
                self.marks.last().copied(),
            ));
        }
        self.tokens.pop_front();
        self.state = State::FlowMappingContent;
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:904` (`yaml_parser_parse_flow_mapping_key`).
    fn flow_mapping_content(&mut self, token: TokenHead) -> Result<Progress, Error> {
        if token.tag == TokenTag::Key {
            self.tokens.pop_front();
            self.state = State::FlowMappingAfterKey;
            return Ok(Progress::Continue);
        }
        if token.tag == TokenTag::FlowMappingEnd {
            return self.close_collection(token, EventKind::MappingEnd);
        }
        self.states.push(State::FlowMappingEmptyValue);
        self.state = State::FlowNode;
        Ok(Progress::Continue)
    }

    /// Port of `parserc.go:904` (`yaml_parser_parse_flow_mapping_key`).
    fn flow_mapping_after_key(&mut self, token: TokenHead) -> Progress {
        if matches!(
            token.tag,
            TokenTag::Value | TokenTag::FlowEntry | TokenTag::FlowMappingEnd
        ) {
            self.state = State::FlowMappingValue;
            return Progress::Event(empty_scalar(token.start));
        }
        self.states.push(State::FlowMappingValue);
        self.state = State::FlowNode;
        Progress::Continue
    }

    /// Port of `parserc.go:970` (`yaml_parser_parse_flow_mapping_value`).
    fn flow_mapping_value(&mut self, token: TokenHead) -> Progress {
        if token.tag == TokenTag::Value {
            self.tokens.pop_front();
            self.state = State::FlowMappingAfterValue;
            return Progress::Continue;
        }
        self.state = State::FlowMappingKey;
        Progress::Event(empty_scalar(token.start))
    }

    /// Port of `parserc.go:970` (`yaml_parser_parse_flow_mapping_value`).
    fn flow_mapping_after_value(&mut self, token: TokenHead) -> Progress {
        if matches!(token.tag, TokenTag::FlowEntry | TokenTag::FlowMappingEnd) {
            self.state = State::FlowMappingKey;
            return Progress::Event(empty_scalar(token.start));
        }
        self.states.push(State::FlowMappingKey);
        self.state = State::FlowNode;
        Progress::Continue
    }

    /// Port of `parserc.go:579,675,770,904` (collection opening).
    fn open_collection(&mut self, token: TokenHead, state: State) {
        self.marks.push(token.start);
        self.tokens.pop_front();
        self.state = state;
    }

    /// Port of `parserc.go:579,675,770,904` (collection closing).
    fn close_collection(&mut self, token: TokenHead, kind: EventKind) -> Result<Progress, Error> {
        self.return_state(token.start)?;
        self.marks.pop();
        self.tokens.pop_front();
        Ok(Progress::Event(event(kind, token.start, token.end)))
    }

    /// Port of `parserc.go:359` (return through the parser state stack).
    fn return_state(&mut self, mark: Mark) -> Result<(), Error> {
        self.state = self
            .states
            .pop()
            .ok_or_else(|| parser_error("invalid parser state stack", mark, None))?;
        Ok(())
    }

    /// Port of `parserc.go:1013` (`yaml_parser_process_directives`).
    fn default_directives(&mut self) {
        self.default_directives_applied = true;
    }
}

fn control_state(state: State) -> State {
    match state {
        State::BlockSequenceAfterEntry(_) => State::BlockSequenceAfterEntry(Mark::default()),
        State::IndentlessSequenceAfterEntry(_) => {
            State::IndentlessSequenceAfterEntry(Mark::default())
        }
        State::BlockMappingAfterKey(_) => State::BlockMappingAfterKey(Mark::default()),
        State::BlockMappingAfterValue(_) => State::BlockMappingAfterValue(Mark::default()),
        State::FlowSequenceEntryMappingAfterValue(_) => {
            State::FlowSequenceEntryMappingAfterValue(Mark::default())
        }
        State::StreamStart
        | State::ImplicitDocumentStart
        | State::DocumentStart
        | State::DocumentContent
        | State::DocumentEnd
        | State::BlockNode
        | State::BlockNodeOrIndentlessSequence
        | State::FlowNode
        | State::BlockSequenceFirstEntry
        | State::BlockSequenceEntry
        | State::IndentlessSequenceEntry
        | State::BlockMappingFirstKey
        | State::BlockMappingKey
        | State::BlockMappingValue
        | State::FlowSequenceFirstEntry
        | State::FlowSequenceEntry
        | State::FlowSequenceContent
        | State::FlowSequenceEntryMappingKey
        | State::FlowSequenceEntryMappingValue
        | State::FlowSequenceEntryMappingEnd
        | State::FlowMappingFirstKey
        | State::FlowMappingKey
        | State::FlowMappingContent
        | State::FlowMappingAfterKey
        | State::FlowMappingValue
        | State::FlowMappingAfterValue
        | State::FlowMappingEmptyValue
        | State::End => state,
    }
}

enum Progress {
    Event(Event),
    Continue,
    Wait,
}

struct TagParts {
    handle: String,
    suffix: String,
    mark: Mark,
}

fn event(kind: EventKind, start: Mark, end: Mark) -> Event {
    Event { kind, start, end }
}

/// Port of `parserc.go:995` (`yaml_parser_process_empty_scalar`).
fn empty_scalar(mark: Mark) -> Event {
    event(
        EventKind::Scalar {
            anchor: Box::default(),
            tag: Box::default(),
            value: String::new(),
            style: ScalarStyle::Plain,
            implicit: true,
        },
        mark,
        mark,
    )
}

/// Port of `parserc.go:76,83` and `decode.go:111` (error presentation).
fn parser_error(message: &str, problem: Mark, context: Option<Mark>) -> Error {
    Error {
        kind: ErrorKind::Parser,
        line: if problem.line == 0 {
            context.map_or(0, |mark| mark.line)
        } else {
            problem.line
        },
        message: message.to_owned(),
        index: Some(problem.index),
    }
}
