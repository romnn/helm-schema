//! Drives a [`Reader`] through each of its input paths and records everything it reports.

use helm_schema_goyaml::{
    Error, Event, EventKind, Mark, Reader, ReaderControl, Syntax, Token, TokenKind,
};

/// One unit of syntax, in the order the reader delivered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A scanner token.
    Token(Token),
    /// A parser event.
    Event(Event),
}

/// Everything a reader reports for one input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Tokens and events, including provisional ones delivered before a later failure.
    pub items: Vec<Item>,
    /// The first error the reader returned; feeding stops there.
    pub error: Option<Error>,
    /// Whether the first document completed.
    pub done: bool,
    /// The validated document end.
    pub end: Option<Mark>,
    /// The final merge key.
    pub control: ReaderControl,
}

impl Outcome {
    /// The parser events alone.
    #[must_use]
    pub fn events(&self) -> Vec<Event> {
        self.items
            .iter()
            .filter_map(|item| match item {
                Item::Event(event) => Some(event.clone()),
                Item::Token(_) => None,
            })
            .collect()
    }
}

/// A reader fed piece by piece; feeding stops at its first error, as a Go caller would.
#[derive(Clone)]
pub struct Session {
    reader: Reader,
    items: Vec<Item>,
    error: Option<Error>,
}

impl Session {
    /// Starts a session on `reader`.
    #[must_use]
    pub fn new(reader: Reader) -> Self {
        Self {
            reader,
            items: Vec::new(),
            error: None,
        }
    }

    fn feed(&mut self, step: impl FnOnce(&mut Reader, &mut Vec<Item>) -> Result<(), Error>) {
        let Self {
            reader,
            items,
            error,
        } = self;
        if error.is_none()
            && let Err(err) = step(reader, items)
        {
            *error = Some(err);
        }
    }

    /// Supplies bytes through `push_bytes_syntax`.
    pub fn push_bytes(&mut self, chunk: &[u8]) {
        self.feed(|reader, items| reader.push_bytes_syntax(chunk, &mut record(items)));
    }

    /// Supplies one character through `step_syntax`.
    pub fn step(&mut self, character: char) {
        self.feed(|reader, items| reader.step_syntax(character, &mut record(items)));
    }

    /// Supplies text through `push_str_syntax`.
    pub fn push_str(&mut self, text: &str) {
        self.feed(|reader, items| reader.push_str_syntax(text, &mut record(items)));
    }

    /// Whether a supplied piece already failed.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.error.is_some()
    }

    /// The current merge key.
    #[must_use]
    pub fn control(&self) -> ReaderControl {
        self.reader.control()
    }

    /// Supplies EOF and reports the outcome.
    #[must_use]
    pub fn finish(mut self) -> Outcome {
        self.feed(|reader, items| reader.finish_syntax(&mut record(items)));
        Outcome {
            done: self.reader.is_done(),
            end: self.reader.document_end(),
            control: self.reader.control(),
            items: self.items,
            error: self.error,
        }
    }
}

fn record(items: &mut Vec<Item>) -> impl FnMut(Syntax<'_>) -> Result<(), Error> + '_ {
    |syntax| {
        items.push(match syntax {
            Syntax::Token(token) => Item::Token(token.clone()),
            Syntax::Event(event) => Item::Event(event.clone()),
        });
        Ok(())
    }
}

/// Clamps cut positions into `0..=len`, sorted, so they describe a partition.
#[must_use]
pub fn partition(len: usize, cuts: &[usize]) -> Vec<usize> {
    let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (len + 1)).collect();
    cuts.push(len);
    cuts.sort_unstable();
    cuts
}

/// Feeds `input` through `push_bytes_syntax` in the chunks that `cuts` delimit, then EOF.
#[must_use]
pub fn bytes(reader: Reader, input: &[u8], cuts: &[usize]) -> Outcome {
    let mut session = Session::new(reader);
    let mut begin = 0;
    for end in partition(input.len(), cuts) {
        session.push_bytes(input.get(begin..end).unwrap_or_default());
        begin = end;
    }
    session.finish()
}

/// Steps every character through `step_syntax`, then EOF.
#[must_use]
pub fn steps(reader: Reader, text: &str) -> Outcome {
    let mut session = Session::new(reader);
    for character in text.chars() {
        session.step(character);
    }
    session.finish()
}

/// Feeds `text` through `push_str_syntax` in chunks cut at character boundaries, then EOF.
#[must_use]
pub fn strs(reader: Reader, text: &str, cuts: &[usize]) -> Outcome {
    let mut session = Session::new(reader);
    let mut begin = 0;
    for mut end in partition(text.len(), cuts) {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let end = end.max(begin);
        session.push_str(text.get(begin..end).unwrap_or_default());
        begin = end;
    }
    session.finish()
}

/// Clears scalar text, which a syntax-only reader never accumulates.
#[must_use]
pub fn without_scalar_text(mut items: Vec<Item>) -> Vec<Item> {
    for item in &mut items {
        let value = match item {
            Item::Token(Token {
                kind: TokenKind::Scalar { value, .. },
                ..
            })
            | Item::Event(Event {
                kind: EventKind::Scalar { value, .. },
                ..
            }) => value,
            Item::Token(_) | Item::Event(_) => continue,
        };
        value.clear();
    }
    items
}

/// Clears absolute character indexes, keeping lines and columns.
#[must_use]
pub fn without_indexes(mut items: Vec<Item>) -> Vec<Item> {
    for item in &mut items {
        let (start, end) = match item {
            Item::Token(Token { start, end, .. }) | Item::Event(Event { start, end, .. }) => {
                (start, end)
            }
        };
        start.index = 0;
        end.index = 0;
    }
    items
}
