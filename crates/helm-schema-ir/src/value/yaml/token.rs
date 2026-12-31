//! Whether an inline choice stays inside the token around it, whichever arm is printed.
//!
//! Text the template computes stands in as one word: the layout has that word there under every
//! arm, and sealing judges the real text. Only an arm whose own bytes leave the token gives the
//! file another structure. An arm that ends the token where Helm refuses it does not: sealing
//! states that failure.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::AHashMap;
use helm_schema_core::Predicate;
use helm_schema_syntax::{ScalarStyle, Span, YamlNode, YamlOwnership};

use super::super::quoted::{self, LexicalState};
use super::super::text::{TextTerm, quote_nil_condition};
use super::super::{Datum, Leaf, TextBuffer, TextPart, Value, ValueNode};
use super::{flow_ancestor, segments_in, token_failures};

type Ends = BTreeSet<LexicalState>;

const TRANSFER_LIMIT: usize = 16_384;

/// The two arms of an inline choice and the skeleton piece that stands for them.
pub(super) struct Choice<'a> {
    pub(super) piece: usize,
    pub(super) arms: [&'a Rc<TextBuffer>; 2],
}

/// The states in which the token `node` ends under some arm of `choice` and Helm reads on, or
/// `None` where an arm's own bytes do something the reader's states do not describe.
pub(super) fn ends(
    owned: &YamlOwnership,
    node: &YamlNode,
    style: ScalarStyle,
    choice: &Choice<'_>,
) -> Option<Ends> {
    let (start, skip) = match style {
        ScalarStyle::DoubleQuoted => (LexicalState::Double, 1),
        ScalarStyle::SingleQuoted => (LexicalState::Single, 1),
        ScalarStyle::Plain if flow_ancestor(owned, node).is_some() => {
            (LexicalState::FlowPlainStart, 0)
        }
        ScalarStyle::Plain => (LexicalState::PlainStart, 0),
    };
    let mut transfer = Transfer::new();
    let mut ends = Ends::from([start]);
    let range = Span::new(node.span.start + skip, node.span.end);
    for segment in segments_in(&owned.skeleton, range) {
        let start = segment.range.start.max(range.start);
        let end = segment.range.end.min(range.end);
        if start >= end {
            continue;
        }
        ends = if !segment.placeholder {
            literal(&ends, owned.skeleton.text.get(start..end)?)?
        } else if segment.piece == choice.piece {
            let mut merged = Ends::new();
            for arm in choice.arms {
                merged.extend(transfer.buffer(arm, &ends)?);
            }
            merged
        } else {
            word(&ends)?
        };
    }
    let mut states = ends
        .into_iter()
        .map(|state| (state, Predicate::True))
        .collect::<BTreeMap<_, _>>();
    let _ = token_failures(owned, node, &mut states);
    Some(states.into_keys().collect())
}

/// Whether a line that begins with a choice begins at the same column under every alternative:
/// each prints a word there, or nothing before the text `behind`. The blanks an alternative prints
/// itself move the line, and an entry is more than a word: the layout then needs those bytes.
pub(super) fn begin_line(arms: [&Rc<TextBuffer>; 2], behind: &str) -> bool {
    let mut transfer = Transfer::new();
    arms.into_iter().all(|arm| {
        transfer
            .buffer(arm, &Ends::from([LexicalState::LineStart]))
            .is_some_and(|ends| {
                ends.iter().all(|end| match end {
                    LexicalState::LineWord => true,
                    LexicalState::LineStart => !behind.starts_with([' ', '\t']),
                    _ => false,
                })
            })
    })
}

struct Transfer {
    known: AHashMap<(*const (), LexicalState), Ends>,
    remaining: usize,
}

impl Transfer {
    fn new() -> Self {
        Self {
            known: AHashMap::new(),
            remaining: TRANSFER_LIMIT,
        }
    }

    fn each(
        &mut self,
        starts: &Ends,
        key: *const (),
        mut end: impl FnMut(&mut Self, &Ends) -> Option<Ends>,
    ) -> Option<Ends> {
        let mut merged = Ends::new();
        for start in starts {
            if let Some(known) = self.known.get(&(key, *start)) {
                merged.extend(known);
                continue;
            }
            self.remaining = self.remaining.checked_sub(1)?;
            let ends = end(self, &Ends::from([*start]))?;
            merged.extend(&ends);
            self.known.insert((key, *start), ends);
        }
        Some(merged)
    }

    fn buffer(&mut self, buffer: &TextBuffer, starts: &Ends) -> Option<Ends> {
        self.each(
            starts,
            std::ptr::from_ref(buffer).cast(),
            |transfer, start| {
                buffer.parts.iter().try_fold(start.clone(), |states, part| {
                    transfer.part(part.content(), states)
                })
            },
        )
    }

    fn part(&mut self, part: &TextPart, starts: Ends) -> Option<Ends> {
        self.remaining = self.remaining.checked_sub(1)?;
        match part {
            TextPart::Bytes(bytes) => literal(&starts, bytes),
            TextPart::Frozen(value) => match value.exact_text() {
                Some(text) => literal(&starts, &text),
                None => self.value(&value.value, &starts),
            },
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                let mut ends = self.buffer(yes, &starts)?;
                ends.extend(self.buffer(no, &starts)?);
                Some(ends)
            }
            TextPart::Repeat(repeat) => {
                let mut ends = starts;
                loop {
                    let mut next = ends.clone();
                    for body in &repeat.bodies {
                        next.extend(self.buffer(body, &ends)?);
                    }
                    if next == ends {
                        break;
                    }
                    ends = next;
                }
                let mut broken = Ends::new();
                for exit in &repeat.breaks {
                    broken.extend(self.buffer(exit, &ends)?);
                }
                ends.extend(broken);
                Some(ends)
            }
            TextPart::Unknown(_) => None,
        }
    }

    fn value(&mut self, value: &Value, starts: &Ends) -> Option<Ends> {
        self.each(
            starts,
            Rc::as_ptr(&value.node).cast(),
            |transfer, start| match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    let mut ends = transfer.value(yes, start)?;
                    ends.extend(transfer.value(no, start)?);
                    Some(ends)
                }
                ValueNode::Leaf(Leaf {
                    datum: Datum::Text(text),
                    origin: _,
                }) => transfer.term(text.term(), start),
                ValueNode::Leaf(_) => word(start),
            },
        )
    }

    fn term(&mut self, term: &TextTerm, starts: &Ends) -> Option<Ends> {
        self.remaining = self.remaining.checked_sub(1)?;
        match term {
            TextTerm::Resolved { term, literal: _ } => self.term(term, starts),
            TextTerm::Quote { value } => {
                let mut ends = literal(starts, "\"0\"")?;
                if quote_nil_condition(value) != Some(Predicate::False) {
                    ends.extend(starts);
                }
                Some(ends)
            }
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => self.buffer(graph, starts),
            TextTerm::Tpl { source: _, result } => self.value(&result.value, starts),
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => word(starts),
            TextTerm::Yaml { .. } | TextTerm::Json { .. } | TextTerm::Indent { .. } => None,
        }
    }
}

fn word(starts: &Ends) -> Option<Ends> {
    literal(starts, "0")
}

fn literal(starts: &Ends, text: &str) -> Option<Ends> {
    starts
        .iter()
        .map(|start| quoted::literal_end(*start, text))
        .collect()
}
