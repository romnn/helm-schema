//! The pinned reader, scanner and parser composed in Go's pull order.

use crate::parser::{Parser, ParserControl};
use crate::reader::ByteReader;
use crate::scanner::{Scanner, ScannerControl};
use crate::types::{Error, ErrorKind, Event, EventKind, Mark, Token};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Outcome {
    Done,
    Failed(Error),
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum OutcomeControl {
    #[default]
    Active,
    PendingDone,
    PendingFailure(ErrorKind),
    Done,
    Failed(ErrorKind),
}

/// Go's raw-cache validation stage, without a text buffer (`readerc.go:56-88`).
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Validator {
    phase: usize,
    pending: Option<Outcome>,
    invalid: Option<Error>,
    committed: Option<Outcome>,
}

impl Validator {
    fn result(&self) -> Result<(), Error> {
        if let Some(Outcome::Failed(err)) = &self.committed {
            Err(err.clone())
        } else {
            Ok(())
        }
    }

    fn commit(&mut self) -> Result<(), Error> {
        if let Some(err) = self.invalid.take() {
            self.committed = Some(Outcome::Failed(err));
        } else if let Some(outcome) = self.pending.take() {
            self.committed = Some(outcome);
        }
        self.result()
    }

    fn active(&self) -> bool {
        self.pending.is_none() && self.invalid.is_none() && self.committed.is_none()
    }
}

/// One unit of syntax a [`Reader`] delivers, in the order the parser consumes it.
///
/// Every token reaches the observer before the events its consumption produces.
#[derive(Clone, Copy, Debug)]
pub enum Syntax<'a> {
    /// A scanner token (`yamlh.go:183-229`).
    Token(&'a Token),
    /// A parser event (`yamlh.go:283-386`).
    Event(&'a Event),
}

/// A cloneable suspended reader of the first YAML document.
///
/// Characters reach the scanner immediately.
/// Its events are provisional until their raw window has been validated: a forbidden
/// character later in the same 512-byte window overrides a pending parser outcome.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Reader {
    bytes: ByteReader,
    validator: Validator,
    scanner: Scanner,
    parser: Parser,
    document_end: Option<Mark>,
    decoded_seen: usize,
    input_seen: bool,
}

/// A content-free merge key retaining all registers that affect future transitions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ReaderControl {
    bytes: Option<ByteReader>,
    phase: usize,
    outcome: OutcomeControl,
    pending_end_offset: Option<isize>,
    scanner: Option<ScannerControl>,
    parser: Option<ParserControl>,
    input_seen: bool,
}

impl Reader {
    /// Creates a reader that validates syntax and marks without accumulating scalar text.
    ///
    /// Emits the same token/event kinds, marks, and errors as [`Self::default`], leaving
    /// scalar values empty.
    #[must_use]
    pub fn syntax_only() -> Self {
        Self {
            scanner: Scanner::syntax_only(),
            ..Self::default()
        }
    }

    /// Steps the scanner immediately with one Unicode symbol.
    ///
    /// Ports `readerc.go:91` and `parserc.go:62`, with the raw validator kept separately.
    /// The observer receives provisional tokens and events; an error rejects the whole document.
    ///
    /// # Errors
    ///
    /// Returns the pinned diagnostic once its raw window or EOF commits the outcome.
    pub fn step_syntax(
        &mut self,
        character: char,
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.validator.committed.is_some() {
            return self.validator.result();
        }
        if !self.input_seen {
            self.bytes.assume_utf8();
            if character == '\u{feff}' {
                self.input_seen = true;
                self.bytes.skip_utf8_bom();
                self.validator.phase = 3;
                return Ok(());
            }
        }
        // Inside one raw window a symbol's bytes decode to the symbol itself, so it skips the
        // byte decoder; a symbol crossing the window boundary takes the byte path.
        let width = character.len_utf8();
        if self.validator.active() && self.validator.phase + width < 512 && self.bytes.utf8_ready()
        {
            self.input_seen = true;
            self.validator.phase += width;
            match self.bytes.accept_utf8(character) {
                Ok(()) => {
                    self.decoded_seen += 1;
                    let mut events = Vec::new();
                    self.scan_character(character, &mut events, observer);
                }
                Err(err) => self.validator.invalid = Some(err),
            }
            return Ok(());
        }
        let mut encoded = [0; 4];
        self.push_bytes_syntax(character.encode_utf8(&mut encoded).as_bytes(), observer)
    }

    /// Supplies a UTF-8 string slice, batching valid characters within each 512-byte
    /// raw validation window before draining tokens and events.
    ///
    /// Produces the exact same tokens, events, diagnostics, and control state as calling
    /// [`Self::step_syntax`] for every character in `text`.
    ///
    /// # Errors
    ///
    /// Returns the pinned diagnostic once its raw window or EOF commits the outcome.
    pub fn push_str_syntax(
        &mut self,
        text: &str,
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.validator.committed.is_some() {
            return self.validator.result();
        }
        let mut rest = text;
        if !self.input_seen && !rest.is_empty() {
            self.bytes.assume_utf8();
            if let Some(after_bom) = rest.strip_prefix('\u{feff}') {
                self.input_seen = true;
                self.bytes.skip_utf8_bom();
                self.validator.phase = 3;
                rest = after_bom;
            }
        }
        let mut events = Vec::new();
        while !rest.is_empty() {
            if self.validator.committed.is_some() {
                return self.validator.result();
            }
            if self.validator.active() && self.bytes.utf8_ready() && self.validator.phase < 511 {
                let max_bytes = 511 - self.validator.phase;
                let rest_bytes = rest.as_bytes();
                let limit = max_bytes.min(rest_bytes.len());
                let ascii_len = rest_bytes
                    .get(..limit)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|&&byte| is_printable_ascii_yaml(byte))
                    .count();
                if ascii_len > 0 {
                    self.input_seen = true;
                    self.validator.phase += ascii_len;
                    self.bytes.accept_ascii_len(ascii_len);
                    self.decoded_seen += ascii_len;
                    self.scanner
                        .push_ascii_slice(rest_bytes.get(..ascii_len).unwrap_or_default());
                    rest = rest.get(ascii_len..).unwrap_or_default();
                    self.drain_with(&mut events, observer);
                    continue;
                }
                let mut consumed = 0_usize;
                let mut scanned = false;
                let mut invalid_err = None;
                for character in rest.chars() {
                    let width = character.len_utf8();
                    if consumed + width > max_bytes {
                        break;
                    }
                    self.input_seen = true;
                    self.validator.phase += width;
                    consumed += width;
                    match self.bytes.accept_utf8(character) {
                        Ok(()) => {
                            self.decoded_seen += 1;
                            self.scanner.push_input(character);
                            scanned = true;
                        }
                        Err(err) => {
                            invalid_err = Some(err);
                            break;
                        }
                    }
                }
                if consumed > 0 {
                    rest = rest.get(consumed..).unwrap_or_default();
                    // Like a character step, a rejected character alone requests no token:
                    // Go fetches nothing until a character decodes (`scannerc.go:652-660`).
                    if scanned {
                        self.drain_with(&mut events, observer);
                    }
                    if let Some(err) = invalid_err {
                        self.validator.invalid = Some(err);
                    }
                    continue;
                }
            }
            let Some(character) = rest.chars().next() else {
                break;
            };
            rest = rest.get(character.len_utf8()..).unwrap_or_default();
            self.step_syntax(character, observer)?;
        }
        Ok(())
    }

    /// Supplies bytes in any partition, retaining only an incomplete UTF prefix.
    ///
    /// Port of `readerc.go:56` (`yaml_parser_update_raw_buffer`).
    /// The validator stores a byte count and pending outcome, never source text.
    ///
    /// # Errors
    ///
    /// Returns the pinned diagnostic when a complete raw window commits it.
    pub fn push_bytes_syntax(
        &mut self,
        input: &[u8],
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.validator.result()?;
        let mut events = Vec::new();
        for &byte in input {
            if self.validator.committed.is_some() {
                break;
            }
            self.input_seen = true;
            self.validator.phase += 1;
            if self.validator.invalid.is_none() {
                match self.bytes.push(byte) {
                    Ok(characters) => {
                        for character in characters {
                            self.decoded_seen += 1;
                            self.scan_character(character, &mut events, observer);
                        }
                    }
                    Err(err) => self.validator.invalid = Some(err),
                }
            }
            if self.validator.phase == 512 {
                self.scanner.close_buffer(self.decoded_seen);
                self.drain_with(&mut events, observer);
                self.validator.commit()?;
                if self.validator.committed.is_none() {
                    self.validator.phase = self.bytes.pending_len();
                    self.scanner.open_buffer();
                }
            }
        }
        Ok(())
    }

    /// Supplies EOF and commits the first document's provisional outcome.
    ///
    /// Port of `readerc.go:91` and `scannerc.go:1020`.
    ///
    /// # Errors
    ///
    /// Returns incomplete UTF, scanner, parser or event-consumer failures in Go's order.
    pub fn finish_syntax(
        &mut self,
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.validator.committed.is_some() {
            return self.validator.result();
        }
        if !self.input_seen {
            self.step_syntax('\n', observer)?;
        }
        if self.validator.pending.is_some() || self.validator.invalid.is_some() {
            return self.validator.commit();
        }
        let mut events = Vec::new();
        match self.bytes.finish() {
            Ok(characters) => {
                for character in characters {
                    self.decoded_seen += 1;
                    self.scan_character(character, &mut events, observer);
                }
            }
            Err(err) => self.validator.invalid = Some(err),
        }
        self.scanner.close_buffer(self.decoded_seen);
        self.scanner.finish_input();
        self.drain_with(&mut events, observer);
        if self.validator.active() {
            events.clear();
            match self.parser.finish_into(&mut events) {
                Ok(()) => self.deliver(&events, observer),
                Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
            }
        }
        self.validator.commit()
    }

    /// Steps the scanner immediately with one Unicode symbol.
    ///
    /// The sink receives provisional events; an error rejects the whole document.
    ///
    /// # Errors
    ///
    /// Returns the pinned diagnostic once its raw window or EOF commits the outcome.
    pub fn step(
        &mut self,
        character: char,
        sink: &mut impl FnMut(&Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.step_syntax(character, &mut events_only(sink))
    }

    /// Supplies bytes in any partition, retaining only an incomplete UTF prefix.
    ///
    /// # Errors
    ///
    /// Returns the pinned diagnostic when a complete raw window commits it.
    pub fn push_bytes(
        &mut self,
        input: &[u8],
        sink: &mut impl FnMut(&Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.push_bytes_syntax(input, &mut events_only(sink))
    }

    /// Supplies EOF and commits the first document's provisional outcome.
    ///
    /// # Errors
    ///
    /// Returns incomplete UTF, scanner, parser or event-consumer failures in Go's order.
    pub fn finish(
        &mut self,
        sink: &mut impl FnMut(&Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.finish_syntax(&mut events_only(sink))
    }

    /// Reports a first-document completion whose raw window has been validated.
    #[must_use]
    pub fn is_done(&self) -> bool {
        matches!(self.validator.committed, Some(Outcome::Done))
    }

    /// Returns the validated document-end mark, or stream end for an empty input.
    #[must_use]
    pub fn document_end(&self) -> Option<Mark> {
        if self.is_done() {
            self.document_end
        } else {
            None
        }
    }

    /// Projects control, omitting consumed text and absolute presentation positions.
    ///
    /// Only an incomplete encoding prefix remains in the byte decoder.
    /// Terminal marks are data; a provisional end retains its offset until validation commits.
    #[must_use]
    pub fn control(&self) -> ReaderControl {
        let outcome = match &self.validator.committed {
            Some(Outcome::Done) => OutcomeControl::Done,
            Some(Outcome::Failed(err)) => OutcomeControl::Failed(err.kind),
            None if self.validator.invalid.is_some() => {
                OutcomeControl::PendingFailure(ErrorKind::Reader)
            }
            None => match &self.validator.pending {
                Some(Outcome::Done) => OutcomeControl::PendingDone,
                Some(Outcome::Failed(err)) => OutcomeControl::PendingFailure(err.kind),
                None => OutcomeControl::Active,
            },
        };
        let terminal = self.validator.committed.is_some();
        let active = self.validator.active();
        let pending_end_offset = if matches!(outcome, OutcomeControl::PendingDone) {
            self.document_end.and_then(|mark| {
                let end = isize::try_from(mark.index).ok()?;
                let input = isize::try_from(self.decoded_seen).ok()?;
                Some(end - input)
            })
        } else {
            None
        };
        ReaderControl {
            bytes: if terminal || self.validator.invalid.is_some() {
                None
            } else {
                Some(self.bytes.control())
            },
            phase: if terminal { 0 } else { self.validator.phase },
            outcome,
            pending_end_offset,
            scanner: active.then(|| self.scanner.control()),
            parser: active.then(|| self.parser.control()),
            input_seen: !terminal && self.input_seen,
        }
    }

    /// Delivers a decoded symbol without waiting for the rest of its raw window.
    fn scan_character(
        &mut self,
        character: char,
        events: &mut Vec<Event>,
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) {
        if self.validator.active() {
            self.scanner.push_input(character);
            self.drain_with(events, observer);
        }
    }

    /// Requests tokens in Go's pull order (`parserc.go:46-60`).
    fn drain_with(
        &mut self,
        events: &mut Vec<Event>,
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) {
        while self.validator.active() {
            match self.scanner.next_token() {
                Ok(Some(token)) => {
                    if let Err(err) = observer(Syntax::Token(&token)) {
                        self.validator.pending = Some(Outcome::Failed(err));
                        break;
                    }
                    events.clear();
                    match self.parser.push_into(token, events) {
                        Ok(()) => self.deliver(events, observer),
                        Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
                    }
                }
                Ok(None) => break,
                Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
            }
        }
    }

    /// Supplies all bytes and EOF, delivering owned events to `sink` without cloning payloads.
    pub(crate) fn read_all_events_owned(
        &mut self,
        input: &[u8],
        sink: &mut impl FnMut(Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.validator.result()?;
        let mut events = Vec::new();
        let mut rest = input;
        while !rest.is_empty() {
            if self.validator.committed.is_some() {
                break;
            }
            if self.validator.active() && self.bytes.utf8_ready() && self.validator.phase < 511 {
                let limit = (511 - self.validator.phase).min(rest.len());
                let ascii_len = rest
                    .get(..limit)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|&&byte| is_printable_ascii_yaml(byte))
                    .count();
                if ascii_len > 0 {
                    self.input_seen = true;
                    self.validator.phase += ascii_len;
                    self.bytes.accept_ascii_len(ascii_len);
                    self.decoded_seen += ascii_len;
                    self.scanner
                        .push_ascii_slice(rest.get(..ascii_len).unwrap_or_default());
                    rest = rest.get(ascii_len..).unwrap_or_default();
                    self.drain_owned(&mut events, sink);
                    continue;
                }
            }
            let Some((&byte, tail)) = rest.split_first() else {
                break;
            };
            rest = tail;
            self.input_seen = true;
            self.validator.phase += 1;
            if self.validator.invalid.is_none() {
                match self.bytes.push(byte) {
                    Ok(characters) => {
                        for character in characters {
                            self.decoded_seen += 1;
                            if self.validator.active() {
                                self.scanner.push_input(character);
                                self.drain_owned(&mut events, sink);
                            }
                        }
                    }
                    Err(err) => self.validator.invalid = Some(err),
                }
            }
            if self.validator.phase == 512 {
                self.scanner.close_buffer(self.decoded_seen);
                self.drain_owned(&mut events, sink);
                self.validator.commit()?;
                if self.validator.committed.is_none() {
                    self.validator.phase = self.bytes.pending_len();
                    self.scanner.open_buffer();
                }
            }
        }
        self.finish_events_owned(&mut events, sink)
    }

    fn finish_events_owned(
        &mut self,
        events: &mut Vec<Event>,
        sink: &mut impl FnMut(Event) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.validator.committed.is_some() {
            return self.validator.result();
        }
        if !self.input_seen {
            self.bytes.assume_utf8();
            self.input_seen = true;
            self.validator.phase += 1;
            self.bytes.accept_ascii_len(1);
            self.decoded_seen += 1;
            if self.validator.active() {
                self.scanner.push_input('\n');
                self.drain_owned(events, sink);
            }
        }
        if self.validator.pending.is_some() || self.validator.invalid.is_some() {
            return self.validator.commit();
        }
        match self.bytes.finish() {
            Ok(characters) => {
                for character in characters {
                    self.decoded_seen += 1;
                    if self.validator.active() {
                        self.scanner.push_input(character);
                        self.drain_owned(events, sink);
                    }
                }
            }
            Err(err) => self.validator.invalid = Some(err),
        }
        self.scanner.close_buffer(self.decoded_seen);
        self.scanner.finish_input();
        self.drain_owned(events, sink);
        if self.validator.active() {
            events.clear();
            match self.parser.finish_into(events) {
                Ok(()) => self.deliver_owned(events, sink),
                Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
            }
        }
        self.validator.commit()
    }

    fn drain_owned(
        &mut self,
        events: &mut Vec<Event>,
        sink: &mut impl FnMut(Event) -> Result<(), Error>,
    ) {
        while self.validator.active() {
            match self.scanner.next_token() {
                Ok(Some(token)) => {
                    events.clear();
                    match self.parser.push_into(token, events) {
                        Ok(()) => self.deliver_owned(events, sink),
                        Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
                    }
                }
                Ok(None) => break,
                Err(err) => self.validator.pending = Some(Outcome::Failed(err)),
            }
        }
    }

    fn deliver_owned(
        &mut self,
        events: &mut Vec<Event>,
        sink: &mut impl FnMut(Event) -> Result<(), Error>,
    ) {
        for event in events.drain(..) {
            if !self.validator.active() {
                break;
            }
            let end_mark = matches!(
                event.kind,
                EventKind::DocumentEnd { .. } | EventKind::StreamEnd
            )
            .then_some(event.end);
            if let Err(err) = sink(event) {
                self.validator.pending = Some(Outcome::Failed(err));
                break;
            }
            if let Some(end) = end_mark {
                self.document_end = Some(end);
                self.validator.pending = Some(Outcome::Done);
            }
        }
    }

    fn deliver(
        &mut self,
        events: &[Event],
        observer: &mut impl FnMut(Syntax<'_>) -> Result<(), Error>,
    ) {
        for event in events {
            if !self.validator.active() {
                break;
            }
            if let Err(err) = observer(Syntax::Event(event)) {
                self.validator.pending = Some(Outcome::Failed(err));
                break;
            }
            if matches!(
                event.kind,
                EventKind::DocumentEnd { .. } | EventKind::StreamEnd
            ) {
                self.document_end = Some(event.end);
                self.validator.pending = Some(Outcome::Done);
            }
        }
    }
}

impl ReaderControl {
    /// Returns this merge key with the 512-byte validation phase forgotten, when the state
    /// half of the guarded merge rule permits it.
    ///
    /// The phase may be forgotten only at a complete UTF-8 boundary, with no pending invalid
    /// character and no U+FEFF at the decoded-buffer head or in unread lookahead. A terminal
    /// key already carries no phase. Otherwise the phase stays observable and this returns
    /// `None`.
    ///
    /// Equal results are guaranteed only while the continuation stays permitted and BOM-free
    /// through the end of its chunk; checking that continuation is the caller's half of the rule.
    #[must_use]
    pub fn phase_free(&self) -> Option<Self> {
        let Self {
            bytes,
            phase: _,
            outcome,
            pending_end_offset: _,
            scanner,
            parser: _,
            input_seen: _,
        } = self;
        match outcome {
            OutcomeControl::Done | OutcomeControl::Failed(_) => return Some(self.clone()),
            OutcomeControl::Active
            | OutcomeControl::PendingDone
            | OutcomeControl::PendingFailure(_) => {}
        }
        let complete = bytes.as_ref().is_some_and(ByteReader::at_utf8_boundary);
        if !complete || scanner.as_ref().is_some_and(ScannerControl::has_live_bom) {
            return None;
        }
        Some(Self {
            phase: 0,
            ..self.clone()
        })
    }
}

/// Whether `byte` is an ASCII byte permitted verbatim by go-yaml's UTF-8 reader.
#[inline]
fn is_printable_ascii_yaml(byte: u8) -> bool {
    matches!(byte, 0x09 | 0x0a | 0x0d | 0x20..=0x7e)
}

/// Adapts an event sink to a syntax observer that ignores tokens.
fn events_only(
    sink: &mut impl FnMut(&Event) -> Result<(), Error>,
) -> impl FnMut(Syntax<'_>) -> Result<(), Error> + '_ {
    move |syntax| match syntax {
        Syntax::Token(_) => Ok(()),
        Syntax::Event(event) => sink(event),
    }
}
