//! Resumable port of go-yaml v2.4.3's `scannerc.go`.
//!
//! The original scanner is Copyright 2006 Kirill Simonov and Copyright 2011-2016
//! Canonical Ltd, distributed under the MIT and Apache 2.0 licenses.

use std::collections::VecDeque;

use crate::types::{Error, ErrorKind, Mark, Token, TokenKind};

mod scalar;
mod tag;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Step {
    Continue,
    Suspend,
    Done,
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct SimpleKey {
    possible: bool,
    required: bool,
    number: usize,
    mark: Mark,
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
enum At {
    #[default]
    Between,
    Dispatch,
    Comment,
    TriviaBreak,
    Plain(scalar::Plain),
    Quoted(scalar::Quoted),
    Block(scalar::Block),
    Anchor {
        start: Mark,
        alias: bool,
        value: String,
    },
    Tag(Box<tag::Tag>),
    Directive(Box<tag::Directive>),
}

/// Scanner state independent of the active token-position enum, enabling in-place
/// mutation of `Scanner::at` without copying its payload on every character.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct ScannerCore {
    look: VecDeque<char>,
    pub(super) mark: Mark,
    pub(super) flow_level: usize,
    pub(super) indent: i32,
    indents: Vec<i32>,
    pub(super) simple_key_allowed: bool,
    simple_keys: Vec<SimpleKey>,
    simple_keys_by_tok: Vec<(usize, usize)>,
    held: VecDeque<Token>,
    parsed: usize,
    started: bool,
    ended: bool,
    eof: bool,
    fetching: bool,
    buffer_head: Option<char>,
    buffer_end: usize,
    buffer_open: bool,
    cache_wait: Option<usize>,
    pub(super) syntax_only: bool,
}

/// The scanner's complete suspended control state.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Scanner {
    at: At,
    core: ScannerCore,
}

/// Scanner control with scalar, anchor and token payloads kept outside equality.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ScannerControl(Scanner);

impl ScannerControl {
    /// Whether U+FEFF is the decoded-buffer head or still unread.
    ///
    /// Go's `is_bom(b, i)` tests the buffer head whatever the cursor (`yamlprivateh.go:80-83`),
    /// so such a character can skip a later column-zero character after the next refill
    /// (`scannerc.go:1443-1453`).
    pub(crate) fn has_live_bom(&self) -> bool {
        let Self(Scanner { at: _, core }) = self;
        core.buffer_head == Some('\u{feff}') || core.look.contains(&'\u{feff}')
    }
}

impl Default for Scanner {
    fn default() -> Self {
        Self {
            at: At::Between,
            core: ScannerCore {
                look: VecDeque::new(),
                mark: Mark::default(),
                flow_level: 0,
                indent: -1,
                indents: Vec::new(),
                simple_key_allowed: true,
                simple_keys: vec![SimpleKey::default()],
                simple_keys_by_tok: Vec::new(),
                held: VecDeque::new(),
                parsed: 0,
                started: false,
                ended: false,
                eof: false,
                fetching: false,
                buffer_head: None,
                buffer_end: 0,
                buffer_open: true,
                cache_wait: None,
                syntax_only: false,
            },
        }
    }
}

impl Scanner {
    /// Creates a scanner that validates syntax and tracks marks without accumulating scalar text.
    pub(crate) fn syntax_only() -> Self {
        let mut scanner = Self::default();
        scanner.core.syntax_only = true;
        scanner
    }

    /// Projects control state, retaining every register consulted by a transition.
    pub fn control(&self) -> ScannerControl {
        let mut scanner = self.clone();
        match &mut scanner.at {
            At::Plain(scalar) => scalar.clear_payload(),
            At::Quoted(scalar) => scalar.clear_payload(),
            At::Block(scalar) => scalar.clear_payload(),
            At::Anchor { start, value, .. } => {
                *start = Mark::default();
                if !value.is_empty() {
                    *value = "a".to_owned();
                }
            }
            At::Tag(tag) => tag.clear_payload(),
            At::Directive(directive) => directive.clear_payload(),
            At::Between | At::Dispatch | At::Comment | At::TriviaBreak => {}
        }
        for token in &mut scanner.core.held {
            token.start = Mark::default();
            token.end = Mark::default();
            clear_token_payload(&mut token.kind);
        }
        for key in &mut scanner.core.simple_keys {
            if key.possible {
                key.mark.line = usize::from(key.mark.line == self.core.mark.line);
                key.mark.index = 1025
                    - self
                        .core
                        .mark
                        .index
                        .saturating_sub(key.mark.index)
                        .min(1025);
                key.number = key
                    .number
                    .checked_sub(self.core.parsed)
                    .map_or(0, |number| 1025 + number);
            } else {
                let number = key
                    .number
                    .checked_sub(self.core.parsed)
                    .map_or(0, |number| 1025 + number);
                *key = SimpleKey {
                    number,
                    ..SimpleKey::default()
                };
            }
        }
        scanner.core.simple_keys_by_tok = scanner
            .core
            .simple_keys_by_tok
            .into_iter()
            .filter_map(|(number, level)| {
                number
                    .checked_sub(self.core.parsed)
                    .map(|number| (1025 + number, level))
            })
            .collect();
        scanner.core.mark.line = 1;
        scanner.core.mark.index = 1025;
        scanner.core.buffer_end = if self.core.buffer_open {
            0
        } else {
            1025 + self.core.buffer_end.saturating_sub(self.core.mark.index)
        };
        if scanner.core.buffer_head.is_some() && scanner.core.buffer_head != Some('\u{feff}') {
            scanner.core.buffer_head = Some('a');
        }
        scanner.core.parsed = 1025;
        scanner.core.syntax_only = false;
        ScannerControl(scanner)
    }

    /// Supplies a slice of validated ASCII bytes without scanning past a parser's demand.
    pub(crate) fn push_ascii_slice(&mut self, bytes: &[u8]) {
        if self.core.eof || self.core.ended {
            return;
        }
        let Some(&first) = bytes.first() else {
            return;
        };
        if self.core.buffer_head.is_none() {
            self.core.buffer_head = Some(char::from(first));
        }
        self.core.look.reserve(bytes.len());
        self.core
            .look
            .extend(bytes.iter().map(|&byte| char::from(byte)));
        self.core.buffer_end = self
            .core
            .buffer_end
            .max(self.core.mark.index + self.core.look.len());
    }

    /// Supplies one decoded character without scanning past a parser's demand.
    pub fn push_input(&mut self, character: char) {
        if !self.core.eof && !self.core.ended {
            if self.core.buffer_head.is_none() {
                self.core.buffer_head = Some(character);
            }
            self.core.look.push_back(character);
            self.core.buffer_end = self
                .core
                .buffer_end
                .max(self.core.mark.index + self.core.look.len());
        }
    }

    /// Records a completed raw window before resuming Go's decoded-cache refill.
    pub fn close_buffer(&mut self, decoded_end: usize) {
        self.core.buffer_end = decoded_end;
        self.core.buffer_open = false;
    }

    /// Allows another raw window to supply the characters requested by `cache`.
    pub fn open_buffer(&mut self) {
        self.core.buffer_open = true;
    }

    /// Marks the end of the decoded stream.
    pub fn finish_input(&mut self) {
        self.core.eof = true;
    }

    /// Returns the next token, or suspends until another character arrives.
    ///
    /// Ports `yaml_parser_scan` (`scannerc.go:571`) and
    /// `yaml_parser_fetch_more_tokens` (`scannerc.go:626`).
    ///
    /// # Errors
    ///
    /// Returns the pinned scanner's syntax or depth error.
    pub fn next_token(&mut self) -> Result<Option<Token>, Error> {
        loop {
            if !self.core.fetching && !self.core.held.is_empty() {
                let blocked = if let Some(level) = self.core.simple_key_get(self.core.parsed) {
                    self.core.valid_key(level)?
                } else {
                    false
                };
                if !blocked {
                    self.core.parsed += 1;
                    return Ok(self.core.held.pop_front());
                }
            }
            if self.core.ended {
                return Ok(None);
            }
            self.core.fetching = true;
            if !self.advance()? {
                return Ok(None);
            }
        }
    }

    /// Ports `yaml_parser_fetch_next_token`, `scannerc.go:652`.
    fn advance(&mut self) -> Result<bool, Error> {
        if !self.core.started {
            self.core.started = true;
            let mark = self.core.mark;
            self.core.token(TokenKind::StreamStart, mark, mark);
            return Ok(true);
        }
        match &mut self.at {
            At::Between => self.between(),
            At::Dispatch => self.dispatch(),
            At::TriviaBreak => self.trivia_break(),
            At::Comment => self.skip_comment(),
            At::Plain(scalar) => match self.core.plain(scalar)? {
                Step::Continue => Ok(true),
                Step::Suspend => Ok(false),
                Step::Done => {
                    self.at = At::Between;
                    Ok(true)
                }
            },
            At::Quoted(scalar) => match self.core.quoted(scalar)? {
                Step::Continue => Ok(true),
                Step::Suspend => Ok(false),
                Step::Done => {
                    self.at = At::Between;
                    Ok(true)
                }
            },
            At::Block(scalar) => match self.core.block(scalar)? {
                Step::Continue => Ok(true),
                Step::Suspend => Ok(false),
                Step::Done => {
                    self.at = At::Between;
                    Ok(true)
                }
            },
            At::Anchor {
                start,
                alias,
                value,
            } => loop {
                if !self.core.available(1) {
                    return Ok(false);
                }
                let character = self.core.peek(0);
                if is_alpha(character) {
                    value.push(self.core.skip());
                } else {
                    if value.is_empty()
                        || !(is_blankz(character)
                            || matches!(character, '?' | ':' | ',' | ']' | '}' | '%' | '@' | '`'))
                    {
                        return Err(self
                            .core
                            .error("did not find expected alphabetic or numeric character"));
                    }
                    let start = *start;
                    let alias = *alias;
                    let name = std::mem::take(value);
                    let kind = if alias {
                        TokenKind::Alias(name)
                    } else {
                        TokenKind::Anchor(name)
                    };
                    let end = self.core.mark;
                    self.core.token(kind, start, end);
                    self.at = At::Between;
                    return Ok(true);
                }
            },
            At::Tag(tag) => match self.core.tag(tag)? {
                Step::Continue => Ok(true),
                Step::Suspend => Ok(false),
                Step::Done => {
                    self.at = At::Between;
                    Ok(true)
                }
            },
            At::Directive(directive) => match self.core.directive(directive)? {
                Step::Continue => Ok(true),
                Step::Suspend => Ok(false),
                Step::Done => {
                    self.at = At::Between;
                    Ok(true)
                }
            },
        }
    }

    fn skip_comment(&mut self) -> Result<bool, Error> {
        if self.core.buffer_open && self.core.cache_wait.is_none() {
            let count = self.core.count_leading(|c| !is_breakz(c));
            if count > 0 {
                self.core.skip_batch(count);
            }
            if !self.core.eof && self.core.look.is_empty() {
                return Ok(false);
            }
            self.at = At::Between;
            return self.trivia_break();
        }
        loop {
            if !self.core.available(1) {
                return Ok(false);
            }
            if is_breakz(self.core.peek(0)) {
                self.at = At::Between;
                return self.trivia_break();
            }
            self.core.skip();
        }
    }

    /// Ports `yaml_parser_scan_to_next_token`, `scannerc.go:1443`.
    fn between(&mut self) -> Result<bool, Error> {
        loop {
            if self.core.buffer_open
                && self.core.cache_wait.is_none()
                && (self.core.mark.column != 0 || self.core.buffer_head != Some('\u{feff}'))
            {
                let allow_tab = self.core.flow_level > 0 || !self.core.simple_key_allowed;
                let count = self
                    .core
                    .count_leading(|c| c == ' ' || (allow_tab && c == '\t'));
                if count > 0 {
                    self.core.skip_batch(count);
                }
                if !self.core.eof && self.core.look.is_empty() {
                    return Ok(false);
                }
                let character = self.core.peek(0);
                if character == '#' {
                    self.at = At::Comment;
                    return Ok(true);
                }
                return self.trivia_break();
            }
            if !self.core.available(1) {
                return Ok(false);
            }
            let character = self.core.peek(0);
            if self.core.mark.column == 0 && self.core.buffer_head == Some('\u{feff}') {
                self.core.skip();
                continue;
            }
            if character == ' '
                || character == '\t' && (self.core.flow_level > 0 || !self.core.simple_key_allowed)
            {
                self.core.skip();
                continue;
            }
            if character == '#' {
                self.at = At::Comment;
                return Ok(true);
            }
            return self.trivia_break();
        }
    }

    /// Ports the trailing break branch of `yaml_parser_scan_to_next_token`, `scannerc.go:1443`.
    fn trivia_break(&mut self) -> Result<bool, Error> {
        let character = self.core.peek(0);
        if is_break(character) {
            if !self.core.available(2) {
                self.at = At::TriviaBreak;
                return Ok(false);
            }
            self.core.line();
            if self.core.flow_level == 0 {
                self.core.simple_key_allowed = true;
            }
            self.at = At::Between;
            return Ok(true);
        }
        let column = i32::try_from(self.core.mark.column)
            .map_err(|_| self.core.error("exceeded max depth of 10000"))?;
        self.core.unroll_indent(column);
        self.dispatch()
    }

    /// Ports the indicator dispatch of `yaml_parser_fetch_next_token`, `scannerc.go:652`.
    #[expect(
        clippy::too_many_lines,
        reason = "The ordered dispatch follows scannerc.go exactly; splitting its overlapping indicator cases obscures their precedence."
    )]
    fn dispatch(&mut self) -> Result<bool, Error> {
        if !self.core.available(4) {
            self.at = At::Dispatch;
            return Ok(false);
        }
        self.at = At::Between;
        let character = self.core.peek(0);
        let start = self.core.mark;
        if character == '\0' {
            if self.core.mark.column != 0 {
                self.core.mark.column = 0;
                self.core.mark.line += 1;
            }
            self.core.unroll_indent(-1);
            self.core.remove_key()?;
            self.core.simple_key_allowed = false;
            let mark = self.core.mark;
            self.core.token(TokenKind::StreamEnd, mark, mark);
            self.core.ended = true;
            return Ok(true);
        }
        if self.core.mark.column == 0 && character == '%' {
            self.core.unroll_indent(-1);
            self.core.remove_key()?;
            self.core.simple_key_allowed = false;
            self.core.skip();
            self.at = At::Directive(Box::new(tag::Directive::new(start)));
            return Ok(true);
        }
        if self.core.document_indicator() {
            self.core.unroll_indent(-1);
            self.core.remove_key()?;
            self.core.simple_key_allowed = false;
            for _ in 0..3 {
                self.core.skip();
            }
            let end = self.core.mark;
            self.core.token(
                if character == '-' {
                    TokenKind::DocumentStart
                } else {
                    TokenKind::DocumentEnd
                },
                start,
                end,
            );
            return Ok(true);
        }
        match character {
            '[' | '{' => {
                self.core.save_key()?;
                self.core.flow_level += 1;
                self.core.simple_keys.push(SimpleKey {
                    mark: self.core.mark,
                    number: self.core.parsed + self.core.held.len(),
                    ..SimpleKey::default()
                });
                if self.core.flow_level > 10000 {
                    return Err(self.core.error("exceeded max depth of 10000"));
                }
                self.core.simple_key_allowed = true;
                self.core.skip();
                let end = self.core.mark;
                self.core.token(
                    if character == '[' {
                        TokenKind::FlowSequenceStart
                    } else {
                        TokenKind::FlowMappingStart
                    },
                    start,
                    end,
                );
            }
            ']' | '}' => {
                self.core.remove_key()?;
                if self.core.flow_level > 0 {
                    self.core.flow_level -= 1;
                    if let Some(key) = self.core.simple_keys.pop() {
                        self.core.simple_key_remove(key.number);
                    }
                }
                self.core.simple_key_allowed = false;
                self.core.skip();
                let end = self.core.mark;
                self.core.token(
                    if character == ']' {
                        TokenKind::FlowSequenceEnd
                    } else {
                        TokenKind::FlowMappingEnd
                    },
                    start,
                    end,
                );
            }
            ',' => {
                self.core.remove_key()?;
                self.core.simple_key_allowed = true;
                self.core.skip();
                let end = self.core.mark;
                self.core.token(TokenKind::FlowEntry, start, end);
            }
            '-' if is_blankz(self.core.peek(1)) => {
                if self.core.flow_level == 0 {
                    if !self.core.simple_key_allowed {
                        return Err(self
                            .core
                            .error("block sequence entries are not allowed in this context"));
                    }
                    self.core.roll_indent(
                        start.column,
                        None,
                        TokenKind::BlockSequenceStart,
                        start,
                    )?;
                }
                self.core.remove_key()?;
                self.core.simple_key_allowed = true;
                self.core.skip();
                let end = self.core.mark;
                self.core.token(TokenKind::BlockEntry, start, end);
            }
            '?' if self.core.flow_level > 0 || is_blankz(self.core.peek(1)) => {
                if self.core.flow_level == 0 {
                    if !self.core.simple_key_allowed {
                        return Err(self
                            .core
                            .error("mapping keys are not allowed in this context"));
                    }
                    self.core.roll_indent(
                        start.column,
                        None,
                        TokenKind::BlockMappingStart,
                        start,
                    )?;
                }
                self.core.remove_key()?;
                self.core.simple_key_allowed = self.core.flow_level == 0;
                self.core.skip();
                let end = self.core.mark;
                self.core.token(TokenKind::Key, start, end);
            }
            ':' if self.core.flow_level > 0 || is_blankz(self.core.peek(1)) => {
                self.core.value()?;
            }
            '*' | '&' => {
                self.core.save_key()?;
                self.core.simple_key_allowed = false;
                self.core.skip();
                self.at = At::Anchor {
                    start,
                    alias: character == '*',
                    value: String::new(),
                };
            }
            '!' => {
                self.core.save_key()?;
                self.core.simple_key_allowed = false;
                self.at = At::Tag(Box::new(tag::Tag::new(start)));
            }
            '|' | '>' if self.core.flow_level == 0 => {
                self.core.remove_key()?;
                self.core.simple_key_allowed = true;
                self.core.skip();
                self.at = At::Block(scalar::Block::new(start, character == '|'));
            }
            '\'' | '"' => {
                self.core.save_key()?;
                self.core.simple_key_allowed = false;
                self.core.skip();
                self.at = At::Quoted(scalar::Quoted::new(start, character == '\''));
            }
            _ => {
                let allowed = !is_blankz(character)
                    && !matches!(
                        character,
                        '-' | '?'
                            | ':'
                            | ','
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '#'
                            | '&'
                            | '*'
                            | '!'
                            | '|'
                            | '>'
                            | '\''
                            | '"'
                            | '%'
                            | '@'
                            | '`'
                    )
                    || character == '-' && !is_blank(self.core.peek(1))
                    || self.core.flow_level == 0
                        && matches!(character, '?' | ':')
                        && !is_blankz(self.core.peek(1));
                if !allowed {
                    return Err(self
                        .core
                        .error("found character that cannot start any token"));
                }
                self.core.save_key()?;
                self.core.simple_key_allowed = false;
                self.at = At::Plain(scalar::Plain::new(start, self.core.indent + 1));
            }
        }
        Ok(true)
    }
}

impl ScannerCore {
    fn simple_key_get(&self, number: usize) -> Option<usize> {
        for &(key_number, level) in &self.simple_keys_by_tok {
            if key_number == number {
                return Some(level);
            }
            if key_number > number {
                return None;
            }
        }
        None
    }

    fn simple_key_insert(&mut self, number: usize, level: usize) {
        if let Some(&(last_number, _)) = self.simple_keys_by_tok.last() {
            if number > last_number {
                self.simple_keys_by_tok.push((number, level));
                return;
            }
            if number == last_number
                && let Some((_, slot)) = self.simple_keys_by_tok.last_mut()
            {
                *slot = level;
                return;
            }
        } else {
            self.simple_keys_by_tok.push((number, level));
            return;
        }
        match self
            .simple_keys_by_tok
            .binary_search_by_key(&number, |&(key_number, _)| key_number)
        {
            Ok(index) => {
                if let Some((_, slot)) = self.simple_keys_by_tok.get_mut(index) {
                    *slot = level;
                }
            }
            Err(index) => self.simple_keys_by_tok.insert(index, (number, level)),
        }
    }

    fn simple_key_remove(&mut self, number: usize) {
        if let Ok(index) = self
            .simple_keys_by_tok
            .binary_search_by_key(&number, |&(key_number, _)| key_number)
        {
            self.simple_keys_by_tok.remove(index);
        }
    }

    /// Ports `cache` (`scannerc.go:485`) and decoded-buffer refill (`readerc.go:91`).
    #[inline]
    pub(super) fn available(&mut self, count: usize) -> bool {
        if self.buffer_open && self.cache_wait.is_none() {
            return self.eof || self.look.len() >= count;
        }
        let remaining = self.buffer_end.saturating_sub(self.mark.index);
        if let Some(wait) = self.cache_wait {
            if self.buffer_open || remaining >= wait {
                self.cache_wait = None;
            } else if self.eof {
                self.buffer_end = self.buffer_end.max(self.mark.index.saturating_add(wait));
                self.cache_wait = None;
            }
        } else if !self.buffer_open && remaining < count {
            self.buffer_head = self.look.front().copied();
            if self.eof {
                self.buffer_end = self.buffer_end.max(self.mark.index.saturating_add(count));
            } else {
                self.cache_wait = Some(count);
            }
        }
        self.eof || self.look.len() >= count
    }

    pub(super) fn peek(&self, offset: usize) -> char {
        self.look.get(offset).copied().unwrap_or('\0')
    }

    #[inline]
    pub(super) fn fast_lookahead_open(&self) -> bool {
        self.buffer_open && self.cache_wait.is_none()
    }

    #[inline]
    pub(super) fn count_leading(&self, mut pred: impl FnMut(char) -> bool) -> usize {
        let (front, back) = self.look.as_slices();
        let mut count = 0_usize;
        for &c in front {
            if !pred(c) {
                return count;
            }
            count += 1;
        }
        for &c in back {
            if !pred(c) {
                return count;
            }
            count += 1;
        }
        count
    }

    #[inline]
    pub(super) fn skip_batch(&mut self, count: usize) {
        self.look.drain(..count);
        self.mark.index += count;
        self.mark.column += count;
    }

    /// Ports `skip`, `scannerc.go:491`.
    pub(super) fn skip(&mut self) -> char {
        let character = self.look.pop_front().unwrap_or('\0');
        self.mark.index += 1;
        self.mark.column += 1;
        character
    }

    /// Ports `read_line` (`scannerc.go:538`) and `skip_line` (`scannerc.go:498`).
    pub(super) fn line(&mut self) -> char {
        let character = self.look.pop_front().unwrap_or('\0');
        self.mark.index += 1;
        if character == '\r' && self.peek(0) == '\n' {
            self.look.pop_front();
            self.mark.index += 1;
        }
        self.mark.column = 0;
        self.mark.line += 1;
        if matches!(character, '\r' | '\n' | '\u{85}') {
            '\n'
        } else {
            character
        }
    }

    /// Ports `yaml_parser_set_scanner_error`, `scannerc.go:600`.
    pub(super) fn error(&self, message: &str) -> Error {
        Error {
            kind: ErrorKind::Scanner,
            line: if self.mark.line == 0 {
                0
            } else {
                self.mark.line + 1
            },
            message: message.to_owned(),
            index: Some(self.mark.index),
        }
    }

    pub(super) fn token(&mut self, kind: TokenKind, start: Mark, end: Mark) {
        if !matches!(
            kind,
            TokenKind::BlockEnd | TokenKind::BlockMappingStart | TokenKind::BlockSequenceStart
        ) {
            self.fetching = false;
        }
        self.held.push_back(Token { kind, start, end });
    }

    /// Ports `yaml_simple_key_is_valid`, `scannerc.go:822`.
    fn valid_key(&mut self, level: usize) -> Result<bool, Error> {
        let Some(key) = self.simple_keys.get(level) else {
            return Ok(false);
        };
        if !key.possible {
            return Ok(false);
        }
        if key.mark.line < self.mark.line || key.mark.index.saturating_add(1024) < self.mark.index {
            if key.required {
                return Err(self.error("could not find expected ':'"));
            }
            if let Some(key) = self.simple_keys.get_mut(level) {
                key.possible = false;
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// Ports `yaml_parser_save_simple_key`, `scannerc.go:850`.
    fn save_key(&mut self) -> Result<(), Error> {
        if self.simple_key_allowed {
            self.remove_key()?;
            let required =
                self.flow_level == 0 && i32::try_from(self.mark.column).ok() == Some(self.indent);
            let number = self.parsed + self.held.len();
            if let Some(key) = self.simple_keys.last_mut() {
                *key = SimpleKey {
                    possible: true,
                    required,
                    number,
                    mark: self.mark,
                };
            }
            let level = self.simple_keys.len().saturating_sub(1);
            self.simple_key_insert(number, level);
        }
        Ok(())
    }

    /// Ports `yaml_parser_remove_simple_key`, `scannerc.go:878`.
    fn remove_key(&mut self) -> Result<(), Error> {
        if self
            .simple_keys
            .last()
            .is_some_and(|key| key.possible && key.required)
        {
            return Err(self.error("could not find expected ':'"));
        }
        if let Some(key) = self.simple_keys.last_mut()
            && key.possible
        {
            key.possible = false;
            let number = key.number;
            self.simple_key_remove(number);
        }
        Ok(())
    }

    /// Ports `yaml_parser_roll_indent`, `scannerc.go:934`.
    fn roll_indent(
        &mut self,
        column: usize,
        number: Option<usize>,
        kind: TokenKind,
        mark: Mark,
    ) -> Result<(), Error> {
        if self.flow_level != 0 {
            return Ok(());
        }
        let column =
            i32::try_from(column).map_err(|_| self.error("exceeded max depth of 10000"))?;
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            if self.indents.len() > 10000 {
                return Err(self.error("exceeded max depth of 10000"));
            }
            let token = Token {
                kind,
                start: mark,
                end: mark,
            };
            if let Some(number) = number.filter(|number| *number >= self.parsed) {
                self.held
                    .insert((number - self.parsed).min(self.held.len()), token);
            } else {
                self.held.push_back(token);
            }
        }
        Ok(())
    }

    /// Ports `yaml_parser_unroll_indent`, `scannerc.go:968`.
    fn unroll_indent(&mut self, column: i32) {
        if self.flow_level != 0 {
            return;
        }
        while self.indent > column {
            let mark = self.mark;
            self.token(TokenKind::BlockEnd, mark, mark);
            self.indent = self.indents.pop().unwrap_or(-1);
        }
    }

    /// Ports `yaml_parser_fetch_value`, `scannerc.go:1278`.
    fn value(&mut self) -> Result<(), Error> {
        let level = self.simple_keys.len().saturating_sub(1);
        if self.valid_key(level)? {
            if let Some(key) = self.simple_keys.get(level).cloned() {
                let position = key
                    .number
                    .checked_sub(self.parsed)
                    .unwrap_or(self.held.len())
                    .min(self.held.len());
                self.held.insert(
                    position,
                    Token {
                        kind: TokenKind::Key,
                        start: key.mark,
                        end: key.mark,
                    },
                );
                self.roll_indent(
                    key.mark.column,
                    Some(key.number),
                    TokenKind::BlockMappingStart,
                    key.mark,
                )?;
                if let Some(key) = self.simple_keys.get_mut(level) {
                    key.possible = false;
                }
                self.simple_key_remove(key.number);
            }
            self.simple_key_allowed = false;
        } else {
            if self.flow_level == 0 {
                if !self.simple_key_allowed {
                    return Err(self.error("mapping values are not allowed in this context"));
                }
                self.roll_indent(
                    self.mark.column,
                    None,
                    TokenKind::BlockMappingStart,
                    self.mark,
                )?;
            }
            self.simple_key_allowed = self.flow_level == 0;
        }
        let start = self.mark;
        self.skip();
        let end = self.mark;
        self.token(TokenKind::Value, start, end);
        Ok(())
    }

    pub(super) fn document_indicator(&self) -> bool {
        self.mark.column == 0
            && ((self.peek(0) == '-' && self.peek(1) == '-' && self.peek(2) == '-')
                || (self.peek(0) == '.' && self.peek(1) == '.' && self.peek(2) == '.'))
            && is_blankz(self.peek(3))
    }
}

/// Ports `is_alpha`, `yamlprivateh.go:26`.
fn is_alpha(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
}
/// Ports `is_blank`, `yamlprivateh.go:96`.
fn is_blank(character: char) -> bool {
    matches!(character, ' ' | '\t')
}
/// Returns whether the character is a YAML line break (`is_break` in `yamlprivateh.go:102`).
#[must_use]
pub fn is_break(character: char) -> bool {
    matches!(character, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}
/// Ports `is_breakz`, `yamlprivateh.go:115`.
fn is_breakz(character: char) -> bool {
    character == '\0' || is_break(character)
}
/// Ports `is_blankz`, `yamlprivateh.go:142`.
fn is_blankz(character: char) -> bool {
    is_blank(character) || is_breakz(character)
}

fn clear_token_payload(kind: &mut TokenKind) {
    match kind {
        TokenKind::Alias(value) | TokenKind::Scalar { value, .. } => value.clear(),
        TokenKind::Anchor(value) if !value.is_empty() => *value = "a".to_owned(),
        TokenKind::StreamStart
        | TokenKind::TagDirective(..)
        | TokenKind::Tag(..)
        | TokenKind::Anchor(_)
        | TokenKind::StreamEnd
        | TokenKind::VersionDirective(_, _)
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
        | TokenKind::Value => {}
    }
}
