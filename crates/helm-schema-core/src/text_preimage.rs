//! Bounded regular-language preimages of an explicit text relation.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::rc::Rc;

use regex_automata::{
    Anchored, Input,
    dfa::{Automaton as _, dense},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// An ASCII character homomorphism surrounded by literal text.
///
/// Non-ASCII sources remain unknown rather than using a guessed Unicode mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TextPreimage {
    /// Text emitted before the source.
    pub before: String,
    /// Text emitted after the source.
    pub after: String,
    /// Changed ASCII characters; absent entries preserve the character.
    pub characters: BTreeMap<u8, String>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct PatternContext {
    relation: TextPreimage,
    pattern: String,
}

thread_local! {
    static PATTERN_PREIMAGES: RefCell<BTreeMap<PatternContext, Option<Rc<AsciiLanguage>>>> = RefCell::default();
}

/// The ASCII sources a relation maps into a pattern's language.
struct AsciiLanguage {
    schema: Value,
    transitions: Vec<[u8; 128]>,
    live: BTreeSet<usize>,
}

impl AsciiLanguage {
    fn excludes(&self, prefix: &str) -> bool {
        let state = prefix.bytes().try_fold(0, |state, byte| {
            let row = self.transitions.get(state)?;
            Some(usize::from(*row.get(usize::from(byte))?))
        });
        state.is_some_and(|state| !self.live.contains(&state))
    }
}

struct SchemaBound {
    value: Value,
    exact: bool,
}

impl SchemaBound {
    fn unknown() -> Self {
        Self {
            value: Value::Bool(true),
            exact: false,
        }
    }
}

impl TextPreimage {
    /// Applies the relation to an ASCII source within the output byte bound.
    #[must_use]
    pub fn apply(&self, text: &str, limit: usize) -> Option<String> {
        if !text.is_ascii() || self.before.len().saturating_add(self.after.len()) > limit {
            return None;
        }
        let mut output = self.before.clone();
        for byte in text.bytes() {
            if let Some(mapped) = self.characters.get(&byte) {
                if output.len().saturating_add(mapped.len()) > limit {
                    return None;
                }
                output.push_str(mapped);
            } else {
                if output.len() == limit {
                    return None;
                }
                output.push(char::from(byte));
            }
        }
        if output.len().saturating_add(self.after.len()) > limit {
            return None;
        }
        output.push_str(&self.after);
        (output.len() <= limit).then_some(output)
    }

    /// Composes this relation followed by `outer`, preserving the byte bound.
    #[must_use]
    pub fn then(&self, outer: &Self) -> Option<Self> {
        let mut result = Self {
            before: outer.apply(&self.before, 4096)?,
            after: String::new(),
            characters: BTreeMap::new(),
        };
        let mapping = Self {
            before: String::new(),
            after: String::new(),
            characters: outer.characters.clone(),
        };
        result
            .before
            .truncate(result.before.len().checked_sub(outer.after.len())?);
        result.after = mapping.apply(&self.after, 4096)? + &outer.after;
        for byte in 0..=127 {
            let source = char::from(byte).to_string();
            let inner = self.characters.get(&byte).unwrap_or(&source);
            let mapped = mapping.apply(inner, 4096)?;
            if mapped != source {
                result.characters.insert(byte, mapped);
            }
        }
        Some(result)
    }

    /// Pulls a Draft7 JSON schema over strings back through the relation.
    ///
    /// Unsupported schemas, exhausted automata and non-ASCII sources widen to unknown.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn schema_preimage(&self, schema: &Value) -> Value {
        let bound = self.schema(schema, &mut 128);
        if bound.value == Value::Bool(true) {
            return json!({});
        }
        json!({"anyOf": [bound.value, {"type": "string", "pattern": r"[^\x00-\x7f]"}, {"not": {"type": "string"}}]})
    }

    /// Whether every proposed start rules out all ASCII continuations.
    #[must_use]
    pub fn excludes_prefixes(&self, pattern: &str, prefixes: &[&str]) -> bool {
        self.pattern(pattern)
            .is_some_and(|language| prefixes.iter().all(|prefix| language.excludes(prefix)))
    }

    fn schema(&self, schema: &Value, remaining: &mut usize) -> SchemaBound {
        let Some(rest) = remaining.checked_sub(1) else {
            return SchemaBound::unknown();
        };
        *remaining = rest;
        let object = match schema {
            Value::Bool(_) => {
                return SchemaBound {
                    value: schema.clone(),
                    exact: true,
                };
            }
            Value::Object(object) => object,
            _ => return SchemaBound::unknown(),
        };
        // Draft7 ignores reference siblings; resolving the reference belongs to the caller.
        if object.contains_key("$ref") {
            return SchemaBound::unknown();
        }
        if let Some(kind) = object.get("type") {
            let string = match kind {
                Value::String(kind) => kind == "string",
                Value::Array(kinds) => kinds.iter().any(|kind| kind.as_str() == Some("string")),
                _ => return SchemaBound::unknown(),
            };
            if !string {
                return SchemaBound {
                    value: Value::Bool(false),
                    exact: true,
                };
            }
        }
        let mut parts = Vec::new();
        let mut exact = true;
        for (keyword, value) in object {
            let part = match keyword.as_str() {
                "$dynamicRef" | "$recursiveRef" | "if" | "then" | "else" | "format" => None,
                "pattern" => value.as_str().and_then(|pattern| self.pattern_schema(pattern)),
                "const" => self.finite(std::iter::once(value)),
                "enum" => value.as_array().and_then(|values|self.finite(values.iter())),
                "minLength" | "maxLength" => value.as_u64().and_then(|width| {
                    if self.characters.is_empty() {
                        let fixed = u64::try_from(self.before.chars().count() + self.after.chars().count()).ok()?;
                        if keyword == "maxLength" && fixed > width {
                            return Some(Value::Bool(false));
                        }
                        return Some(json!({(keyword): width.saturating_sub(fixed)}));
                    }
                    let pattern = if keyword == "minLength" { format!(r"^[\s\S]{{{width},}}$") } else { format!(r"^[\s\S]{{0,{width}}}$") };
                    self.pattern_schema(&pattern)
                }),
                "not" => {
                    // Negation reverses the error polarity and therefore requires exactness.
                    let inner = self.schema(value, remaining);
                    inner.exact.then(||json!({"not":inner.value}))
                }
                "allOf" | "anyOf" | "oneOf" => value.as_array().and_then(|values| {
                    let children = values.iter().map(|value|self.schema(value, remaining)).collect::<Vec<_>>();
                    let complete = children.iter().all(|child|child.exact);
                    if keyword == "oneOf" && !complete { return None; }
                    exact &= complete;
                    Some(json!({keyword: children.into_iter().map(|child|child.value).collect::<Vec<_>>()}))
                }),
                _ => continue,
            };
            match part {
                Some(part) => parts.push(part),
                None => exact = false,
            }
        }
        SchemaBound {
            value: match parts.as_slice() {
                [] => Value::Bool(true),
                [part] => part.clone(),
                _ => json!({"allOf":parts}),
            },
            exact,
        }
    }

    fn finite<'a>(&self, values: impl Iterator<Item = &'a Value>) -> Option<Value> {
        let patterns = values
            .filter_map(Value::as_str)
            .map(|text| self.pattern_schema(&format!("^{}$", crate::escape_regex_literal(text))))
            .collect::<Option<Vec<_>>>()?;
        Some(if patterns.is_empty() {
            Value::Bool(false)
        } else {
            json!({"anyOf": patterns})
        })
    }

    fn pattern_schema(&self, pattern: &str) -> Option<Value> {
        Some(self.pattern(pattern)?.schema.clone())
    }

    fn pattern(&self, pattern: &str) -> Option<Rc<AsciiLanguage>> {
        if pattern.len() > 16 * 1024
            || self.before.len() + self.after.len() > 4096
            || self.characters.len() > 128
            || !self.before.is_ascii()
            || !self.after.is_ascii()
            || self
                .characters
                .values()
                .any(|text| text.len() > 4096 || !text.is_ascii())
        {
            return None;
        }
        let key = PatternContext {
            relation: self.clone(),
            pattern: pattern.to_owned(),
        };
        if let Some(result) = PATTERN_PREIMAGES.with_borrow(|cache| cache.get(&key).cloned()) {
            return result;
        }
        let result = self.compile_pattern(pattern).map(Rc::new);
        PATTERN_PREIMAGES.with_borrow_mut(|cache| {
            if cache.len() >= 128 {
                cache.clear();
            }
            cache.insert(key, result.clone());
        });
        result
    }

    #[tracing::instrument(skip_all)]
    fn compile_pattern(&self, pattern: &str) -> Option<AsciiLanguage> {
        let dfa = pattern_automaton(pattern)?;
        let mut start = dfa
            .start_state_forward(&Input::new(b"").anchored(Anchored::Yes))
            .ok()?;
        for byte in self.before.bytes() {
            start = dfa.next_state(start, byte);
        }
        let mut states = vec![start];
        let mut transitions = Vec::new();
        let mut edges = Vec::new();
        let mut index = 0;
        while let Some(state) = states.get(index).copied() {
            if states.len() > 64 || dfa.is_quit_state(state) {
                return None;
            }
            let mut row = [0; 128];
            let mut targets = BTreeMap::<usize, Vec<u8>>::new();
            for byte in 0..=127 {
                let mut next = state;
                if let Some(mapped) = self.characters.get(&byte) {
                    for byte in mapped.bytes() {
                        next = dfa.next_state(next, byte);
                    }
                } else {
                    next = dfa.next_state(next, byte);
                }
                let target = if let Some(target) = states.iter().position(|state| *state == next) {
                    target
                } else {
                    states.push(next);
                    states.len() - 1
                };
                *row.get_mut(usize::from(byte))? = u8::try_from(target).ok()?;
                targets.entry(target).or_default().push(byte);
            }
            transitions.push(row);
            for (target, bytes) in targets {
                let class = regex_character_class(bytes.into_iter().map(char::from))?;
                edges.push(RegularTransition {
                    from: index,
                    to: target,
                    pattern: class,
                });
            }
            index += 1;
        }
        let entry = states.len();
        let exit = entry + 1;
        edges.push(RegularTransition {
            from: entry,
            to: 0,
            pattern: String::new(),
        });
        for (index, mut state) in states.iter().copied().enumerate() {
            for byte in self.after.bytes() {
                state = dfa.next_state(state, byte);
            }
            if dfa.is_match_state(dfa.next_eoi_state(state)) {
                edges.push(RegularTransition {
                    from: index,
                    to: exit,
                    pattern: String::new(),
                });
            }
        }
        // Follow edges backwards from the exit. It already accounts for the suffix.
        let mut live = BTreeSet::from([exit]);
        loop {
            let previous = live.len();
            for edge in edges.iter().rev() {
                if live.contains(&edge.to) {
                    live.insert(edge.from);
                }
            }
            if live.len() == previous {
                break;
            }
        }
        let schema = if live.contains(&entry) {
            let pattern = RegularLanguage {
                transitions: edges,
                start: entry,
                end: exit,
                states: states.len(),
            }
            .eliminate()?;
            json!({"pattern": format!("^(?:{pattern})$")})
        } else {
            Value::Bool(false)
        };
        Some(AsciiLanguage {
            schema,
            transitions,
            live,
        })
    }
}

fn pattern_automaton(pattern: &str) -> Option<dense::DFA<Vec<u32>>> {
    if !crate::pattern_dialect::portable_ascii_pattern(pattern) {
        return None;
    }
    dense::Builder::new()
        .syntax(
            regex_automata::util::syntax::Config::new()
                .unicode(false)
                .utf8(false)
                .crlf(true),
        )
        .configure(
            dense::Config::new()
                .dfa_size_limit(Some(1024 * 1024))
                .determinize_size_limit(Some(4 * 1024 * 1024)),
        )
        .build(&format!(r"\A[\s\S]*(?:{pattern})[\s\S]*\z"))
        .ok()
}

/// The states a deterministic character automaton ends in on the words of a full-match pattern.
///
/// `step` reads one ASCII character; `None` from it, and any non-ASCII byte a word may contain,
/// yields a `None` member: some word has no known end. The whole result is `None` when the
/// pattern is not portable ASCII or the product exceeds `limit` states.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn pattern_end_states<S: Clone + Ord>(
    pattern: &str,
    start: S,
    mut step: impl FnMut(&S, char) -> Option<S>,
    limit: usize,
) -> Option<BTreeSet<Option<S>>> {
    if !crate::pattern_dialect::portable_ascii_pattern(pattern) {
        return None;
    }
    let dfa = dense::Builder::new()
        .syntax(
            regex_automata::util::syntax::Config::new()
                .unicode(false)
                .utf8(false)
                .crlf(true),
        )
        .configure(
            dense::Config::new()
                .dfa_size_limit(Some(1024 * 1024))
                .determinize_size_limit(Some(4 * 1024 * 1024)),
        )
        .build(&format!(r"\A(?:{pattern})\z"))
        .ok()?;
    let initial = dfa
        .start_state_forward(&Input::new(b"").anchored(Anchored::Yes))
        .ok()?;
    let mut seen = BTreeSet::from([(initial, Some(start.clone()))]);
    let mut pending = vec![(initial, Some(start))];
    let mut ends = BTreeSet::new();
    while let Some((word, automaton)) = pending.pop() {
        if dfa.is_quit_state(word) {
            return None;
        }
        if dfa.is_match_state(dfa.next_eoi_state(word)) {
            ends.insert(automaton.clone());
        }
        for byte in 0..=u8::MAX {
            let next = dfa.next_state(word, byte);
            if dfa.is_dead_state(next) {
                continue;
            }
            let advanced = match &automaton {
                Some(state) if byte.is_ascii() => step(state, char::from(byte)),
                Some(_) | None => None,
            };
            if seen.insert((next, advanced.clone())) {
                if seen.len() > limit {
                    return None;
                }
                pending.push((next, advanced));
            }
        }
    }
    Some(ends)
}

/// A regular expression labelling one directed edge.
#[derive(Clone)]
pub struct RegularTransition {
    /// Source vertex.
    pub from: usize,
    /// Destination vertex.
    pub to: usize,
    /// Edge language; an empty string is epsilon.
    pub pattern: String,
}

/// A finite labelled graph with two retained boundary vertices.
pub struct RegularLanguage {
    /// Directed edges, including epsilon transitions.
    pub transitions: Vec<RegularTransition>,
    /// Entry vertex outside the eliminated range.
    pub start: usize,
    /// Exit vertex outside the eliminated range.
    pub end: usize,
    /// Vertices `0..states` are eliminated in reverse order.
    pub states: usize,
}

impl RegularLanguage {
    /// Eliminates intermediate vertices, retaining the entry-to-exit language.
    ///
    /// Expressions exceeding 16 KiB abstain; absent paths have no language.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn eliminate(self) -> Option<String> {
        let Self {
            transitions,
            start,
            end,
            states,
        } = self;
        let width = states
            .max(start.saturating_add(1))
            .max(end.saturating_add(1));
        let mut edges = vec![None; width.checked_mul(width)?];
        for RegularTransition { from, to, pattern } in transitions {
            let slot = edges.get_mut(from.checked_mul(width)?.checked_add(to)?)?;
            connect_slot(slot, pattern)?;
        }
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        for removed in (0..states).rev() {
            let self_loop = edges.get_mut(removed * width + removed)?.take();
            incoming.clear();
            outgoing.clear();
            for from in (0..removed).chain([start, end]) {
                if from == removed {
                    continue;
                }
                if let Some(before) = edges.get_mut(from * width + removed)?.take() {
                    incoming.push((from, before));
                }
            }
            for to in (0..removed).chain([start, end]) {
                if to == removed {
                    continue;
                }
                if let Some(after) = edges.get_mut(removed * width + to)?.take() {
                    outgoing.push((to, after));
                }
            }
            if incoming.is_empty() || outgoing.is_empty() {
                continue;
            }
            let repeated = self_loop.map_or_else(String::new, |text| format!("(?:{text})*"));
            for (from, before) in &incoming {
                for (to, after) in &outgoing {
                    let pattern = format!("{before}{repeated}{after}");
                    let slot = edges.get_mut(*from * width + *to)?;
                    connect_slot(slot, pattern)?;
                }
            }
        }
        edges.get_mut(start * width + end)?.take()
    }

    /// Eliminates shared intermediate vertices once for multiple disjoint exit sets.
    ///
    /// Returns the exact same result as running [`Self::eliminate`] independently for each exit
    /// state list, with `entry = states` connected by epsilon to `start_state`.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn eliminate_targets(
        transitions: &[RegularTransition],
        states: usize,
        start_state: usize,
        target_exits: &[Vec<usize>],
    ) -> Vec<Option<String>> {
        let target_count = target_exits.len();
        if target_count == 0 || start_state >= states {
            return vec![None; target_count];
        }
        let entry = states;
        let width = states + 1;
        let Some(mut internal) = build_internal_matrix(transitions, width, entry, start_state)
        else {
            return vec![None; target_count];
        };
        let (mut exits, mut aborted) = seed_target_exits(target_exits, width);
        let mut incoming = Vec::new();
        let mut outgoing_internal = Vec::new();
        let mut outgoing_exits = Vec::new();
        for removed in (0..states).rev() {
            let self_loop = internal
                .get_mut(removed * width + removed)
                .and_then(Option::take);
            incoming.clear();
            outgoing_internal.clear();
            outgoing_exits.clear();
            for from in (0..removed).chain([entry]) {
                if let Some(before) = internal
                    .get_mut(from * width + removed)
                    .and_then(Option::take)
                {
                    incoming.push((from, before));
                }
            }
            for to in 0..removed {
                if let Some(after) = internal
                    .get_mut(removed * width + to)
                    .and_then(Option::take)
                {
                    outgoing_internal.push((to, after));
                }
            }
            for (target_index, column) in exits.iter_mut().enumerate() {
                if aborted.get(target_index).copied().unwrap_or(true) {
                    continue;
                }
                if let Some(after) = column.get_mut(removed).and_then(Option::take) {
                    outgoing_exits.push((target_index, after));
                }
            }
            if incoming.is_empty() || (outgoing_internal.is_empty() && outgoing_exits.is_empty()) {
                continue;
            }
            let repeated = self_loop.map_or_else(String::new, |text| format!("(?:{text})*"));
            for (from, before) in &incoming {
                for (to, after) in &outgoing_internal {
                    let pattern = format!("{before}{repeated}{after}");
                    let Some(slot) = internal.get_mut(*from * width + *to) else {
                        return vec![None; target_count];
                    };
                    if connect_slot(slot, pattern).is_none() {
                        return vec![None; target_count];
                    }
                }
                for (target_index, after) in &outgoing_exits {
                    if aborted.get(*target_index).copied().unwrap_or(true) {
                        continue;
                    }
                    let pattern = format!("{before}{repeated}{after}");
                    let failed = exits
                        .get_mut(*target_index)
                        .and_then(|column| column.get_mut(*from))
                        .is_none_or(|slot| connect_slot(slot, pattern).is_none());
                    if failed {
                        if let Some(flag) = aborted.get_mut(*target_index) {
                            *flag = true;
                        }
                        if let Some(column) = exits.get_mut(*target_index) {
                            column.fill(None);
                        }
                    }
                }
            }
        }
        exits
            .into_iter()
            .enumerate()
            .map(|(target_index, mut column)| {
                if aborted.get(target_index).copied().unwrap_or(true) {
                    None
                } else {
                    column.get_mut(entry).and_then(Option::take)
                }
            })
            .collect()
    }
}

fn build_internal_matrix(
    transitions: &[RegularTransition],
    width: usize,
    entry: usize,
    start_state: usize,
) -> Option<Vec<Option<String>>> {
    let matrix_len = width.checked_mul(width)?;
    let mut internal: Vec<Option<String>> = vec![None; matrix_len];
    for RegularTransition { from, to, pattern } in transitions {
        let slot = from
            .checked_mul(width)
            .and_then(|row| row.checked_add(*to))
            .and_then(|index| internal.get_mut(index))?;
        connect_slot(slot, pattern.clone())?;
    }
    let slot = internal.get_mut(entry * width + start_state)?;
    connect_slot(slot, String::new())?;
    Some(internal)
}

fn seed_target_exits(
    target_exits: &[Vec<usize>],
    width: usize,
) -> (Vec<Vec<Option<String>>>, Vec<bool>) {
    let target_count = target_exits.len();
    let mut exits: Vec<Vec<Option<String>>> = vec![vec![None; width]; target_count];
    let mut aborted = vec![false; target_count];
    for (target_index, accepting) in target_exits.iter().enumerate() {
        if let Some(column) = exits.get_mut(target_index) {
            for &state_index in accepting {
                if let Some(slot) = column.get_mut(state_index)
                    && connect_slot(slot, String::new()).is_none()
                {
                    if let Some(flag) = aborted.get_mut(target_index) {
                        *flag = true;
                    }
                    column.fill(None);
                    break;
                }
            }
        }
    }
    (exits, aborted)
}

fn connect_slot(slot: &mut Option<String>, pattern: String) -> Option<()> {
    let next = match slot.take() {
        Some(previous) if previous != pattern => format!("(?:{previous}|{pattern})"),
        Some(previous) => previous,
        None => pattern,
    };
    if next.len() > 16 * 1024 {
        return None;
    }
    *slot = Some(next);
    Some(())
}

/// Encodes a finite character set in the regex dialect shared by schema consumers.
/// Empty sets abstain rather than emitting an invalid character class.
#[must_use]
pub fn regex_character_class(characters: impl IntoIterator<Item = char>) -> Option<String> {
    let mut characters = characters.into_iter().peekable();
    characters.peek()?;
    let mut class = String::from("[");
    while let Some(first) = characters.next() {
        let mut last = first;
        while characters
            .peek()
            .is_some_and(|next| u32::from(*next) == u32::from(last) + 1)
        {
            last = characters.next()?;
        }
        class_character(&mut class, first)?;
        if last != first {
            class.push('-');
            class_character(&mut class, last)?;
        }
    }
    class.push(']');
    Some(class)
}

fn class_character(output: &mut String, character: char) -> Option<()> {
    if character <= '\u{ff}' {
        write!(output, r"\x{:02x}", u32::from(character)).ok()?;
    } else {
        output.push(character);
    }
    Some(())
}

#[cfg(test)]
#[path = "tests/text_preimage.rs"]
mod tests;
