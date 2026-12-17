//! An `arbitrary`-derived YAML stream, printed to text for the reader targets.
//!
//! The type covers block and flow collections, every scalar style, anchors and aliases, tags,
//! directives, multi-document streams and comments. Printing aims for valid YAML but does not
//! insist on it: an alias with properties or a key that cannot be simple still reaches the
//! reader, which is the point.

use arbitrary::Arbitrary;

/// A YAML stream.
#[derive(Arbitrary, Debug)]
pub struct Stream {
    /// Prefix the stream with a UTF-8 byte-order mark.
    pub bom: bool,
    /// The documents, separated by explicit markers.
    pub documents: Vec<Document>,
    /// The line break used throughout.
    pub newline: Newline,
    /// Whether the last line ends with a break.
    pub trailing_break: bool,
    /// Seed for the partitions the chunk checks use.
    pub cuts: u64,
}

/// A YAML line break.
#[derive(Arbitrary, Clone, Copy, Debug)]
pub enum Newline {
    /// LF.
    Lf,
    /// CR LF.
    CrLf,
    /// CR alone.
    Cr,
    /// NEL, a YAML 1.1 break.
    Nel,
    /// LINE SEPARATOR.
    LineSeparator,
}

/// One document.
#[derive(Arbitrary, Debug)]
pub struct Document {
    /// Directives before the explicit start.
    pub directives: Vec<Directive>,
    /// Print `---` even for the first document.
    pub explicit_start: bool,
    /// Print `...` after the document.
    pub explicit_end: bool,
    /// A comment line before the content.
    pub comment: Option<Word>,
    /// The root node.
    pub root: Option<Node>,
}

/// A directive line.
#[derive(Arbitrary, Debug)]
pub enum Directive {
    /// `%YAML major.minor`.
    Yaml(u8, u8),
    /// `%TAG handle prefix`.
    Tag(Handle, Word),
    /// An unknown directive, which go-yaml ignores.
    Reserved(Word),
}

/// A tag handle.
#[derive(Arbitrary, Debug)]
pub enum Handle {
    /// `!`.
    Primary,
    /// `!!`.
    Secondary,
    /// `!name!`.
    Named(Name),
}

/// A node with optional properties and a trailing comment.
#[derive(Arbitrary, Debug)]
pub struct Node {
    /// `&name`.
    pub anchor: Option<Name>,
    /// A tag property.
    pub tag: Option<Tag>,
    /// The content.
    pub body: Body,
    /// A comment after a scalar.
    pub comment: Option<Word>,
}

/// A tag property.
#[derive(Arbitrary, Debug)]
pub enum Tag {
    /// `!!name` with a core schema name.
    Core(CoreTag),
    /// `!suffix`.
    Local(Word),
    /// `!<uri>`.
    Verbatim(Word),
    /// `!name!suffix`.
    Named(Name, Word),
    /// `!` alone, the non-specific tag.
    NonSpecific,
}

/// The YAML 1.1 types go-yaml resolves.
#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum CoreTag {
    /// `!!str`.
    Str,
    /// `!!int`.
    Int,
    /// `!!float`.
    Float,
    /// `!!bool`.
    Bool,
    /// `!!null`.
    Null,
    /// `!!binary`.
    Binary,
    /// `!!timestamp`.
    Timestamp,
    /// `!!map`.
    Map,
    /// `!!seq`.
    Seq,
    /// `!!merge`.
    Merge,
    /// `!!set`.
    Set,
    /// `!!omap`.
    Omap,
}

/// Node content.
#[derive(Arbitrary, Debug)]
pub enum Body {
    /// A scalar.
    Scalar(Scalar),
    /// `*name`.
    Alias(Name),
    /// A block sequence, or `[]` when empty.
    BlockSequence(Vec<Node>),
    /// A block mapping, or `{}` when empty.
    BlockMapping(Vec<Pair>),
    /// A flow sequence.
    FlowSequence(Vec<Node>),
    /// A flow mapping.
    FlowMapping(Vec<Pair>),
}

/// A mapping entry.
#[derive(Arbitrary, Debug)]
pub struct Pair {
    /// The key.
    pub key: Node,
    /// The value; `None` prints an empty value.
    pub value: Option<Node>,
    /// Print an explicit `? ` key indicator.
    pub explicit: bool,
}

/// A scalar and its presentation.
#[derive(Arbitrary, Debug)]
pub struct Scalar {
    /// Presentation style.
    pub style: Style,
    /// Content lines; plain and quoted scalars fold them.
    pub lines: Vec<Text>,
}

/// Scalar presentation.
#[derive(Arbitrary, Debug)]
pub enum Style {
    /// Unquoted.
    Plain,
    /// `'…'`.
    Single,
    /// `"…"` with an escape table.
    Double,
    /// `|` with chomping and an optional indentation indicator.
    Literal(Chomp, Option<u8>),
    /// `>` with chomping and an optional indentation indicator.
    Folded(Chomp, Option<u8>),
}

/// Block chomping.
#[derive(Arbitrary, Debug)]
pub enum Chomp {
    /// No indicator.
    Clip,
    /// `-`.
    Strip,
    /// `+`.
    Keep,
}

/// Scalar text.
#[derive(Arbitrary, Debug)]
pub enum Text {
    /// A word with YAML 1.1 resolution significance.
    Special(u8),
    /// A short vocabulary word.
    Word(Word),
    /// An integer.
    Int(i64),
    /// A float, printed by Rust.
    Float(f64),
    /// A double-quoted escape sequence; plain and single styles print it verbatim.
    Escape(u8),
}

/// A short word, from a vocabulary or arbitrary characters.
#[derive(Arbitrary, Debug)]
pub enum Word {
    /// A vocabulary entry.
    Vocabulary(u8),
    /// Arbitrary characters, truncated when printed.
    Raw(String),
}

/// An anchor, alias or handle name from a small set, so aliases often resolve.
#[derive(Arbitrary, Debug, Clone, Copy)]
pub struct Name(pub u8);

const SPECIALS: &[&str] = &[
    "yes",
    "Yes",
    "YES",
    "no",
    "No",
    "NO",
    "on",
    "On",
    "ON",
    "off",
    "Off",
    "OFF",
    "y",
    "Y",
    "n",
    "N",
    "true",
    "True",
    "TRUE",
    "false",
    "False",
    "FALSE",
    "null",
    "Null",
    "NULL",
    "~",
    "",
    "0",
    "-0",
    "+12",
    "012",
    "0o17",
    "0x1F",
    "-0x1F",
    "0b101",
    "-0b101",
    "1_000",
    "1:20",
    "190:20:30",
    "-1:30",
    "1.5",
    "-.5",
    "+.5",
    "1.",
    ".inf",
    "-.Inf",
    "+.INF",
    ".nan",
    ".NaN",
    "1e3",
    "1.e+3",
    "6.8523015e+5",
    "685.230_15e+03",
    "1_2.3_4",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "18446744073709551615",
    "18446744073709551616",
    "0x8000000000000000",
    "0xFFFFFFFFFFFFFFFF",
    "0x10000000000000000",
    "0b1111111111111111111111111111111111111111111111111111111111111111",
    "1e309",
    "-1e309",
    "2001-12-14",
    "2001-12-14t21:59:43.10-05:00",
    "2001-12-14 21:59:43.10 -5",
    "2002-1-1",
    "2001-12-14T21:59:43Z",
    "<<",
    "=",
    "<no value>",
    "---",
    "...",
    "- a",
    "? a",
    "a: b",
    "a #b",
    "a#b",
    "'a'",
    "\"a\"",
    "@a",
    "`a",
    "%a",
    "!a",
    "&a",
    "*a",
    "|",
    ">",
    "[a]",
    "{a: b}",
    "a,b",
    "8_0",
    "0.",
    "-",
    ":",
    "?",
    "0o",
    "0x",
    "0b",
    "+",
    ".",
    "YQ==",
    "/w==",
    "Zm9v YmFy",
];

const VOCABULARY: &[&str] = &[
    "a",
    "b",
    "key",
    "value",
    "x y",
    "\u{e9}t\u{e9}",
    "\u{10000}",
    "a:b",
    "a\tb",
    "a  b",
    "1",
    "2",
    "true",
    "null",
    "<<",
    "apiVersion",
    "kind",
    "metadata",
    "name",
    "v1",
    "\u{feff}",
    "\u{85}",
    "\u{2028}",
    "\u{a0}",
    "\u{fffe}",
    "\u{0}",
    "\u{7}",
    "\u{1b}",
    "\u{7f}",
    "\u{d7ff}",
    "\u{e000}",
    "\u{fffd}",
];

const ESCAPES: &[&str] = &[
    "\\0",
    "\\a",
    "\\b",
    "\\t",
    "\\\t",
    "\\n",
    "\\v",
    "\\f",
    "\\r",
    "\\e",
    "\\ ",
    "\\\"",
    "\\/",
    "\\\\",
    "\\N",
    "\\_",
    "\\L",
    "\\P",
    "\\x41",
    "\\xff",
    "\\u00e9",
    "\\ud800",
    "\\U0001F600",
    "\\U00110000",
    "\\q",
    "\\x4",
    "\\",
];

const MAX_DEPTH: usize = 6;
const MAX_ITEMS: usize = 6;
const MAX_DOCUMENTS: usize = 3;
const MAX_LINES: usize = 4;
const MAX_RAW: usize = 12;

fn pick<'a>(table: &[&'a str], index: u8) -> &'a str {
    table
        .get(usize::from(index) % table.len())
        .copied()
        .unwrap_or_default()
}

impl Word {
    fn text(&self) -> String {
        match self {
            Self::Vocabulary(index) => pick(VOCABULARY, *index).to_owned(),
            Self::Raw(raw) => raw.chars().take(MAX_RAW).collect(),
        }
    }
}

impl Name {
    fn text(self) -> String {
        format!("n{}", self.0 % 4)
    }
}

impl Text {
    fn text(&self, double: bool) -> String {
        match self {
            Self::Special(index) => pick(SPECIALS, *index).to_owned(),
            Self::Word(word) => word.text(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => value.to_string(),
            Self::Escape(index) if double => pick(ESCAPES, *index).to_owned(),
            Self::Escape(index) => pick(ESCAPES, *index).replace('\\', "/"),
        }
    }
}

impl CoreTag {
    fn name(self) -> &'static str {
        match self {
            Self::Str => "str",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Null => "null",
            Self::Binary => "binary",
            Self::Timestamp => "timestamp",
            Self::Map => "map",
            Self::Seq => "seq",
            Self::Merge => "merge",
            Self::Set => "set",
            Self::Omap => "omap",
        }
    }
}

impl Tag {
    fn text(&self) -> String {
        match self {
            Self::Core(core) => format!("!!{}", core.name()),
            Self::Local(word) => format!("!{}", word.text()),
            Self::Verbatim(word) => format!("!<{}>", word.text()),
            Self::Named(name, word) => format!("!{}!{}", name.text(), word.text()),
            Self::NonSpecific => "!".to_owned(),
        }
    }
}

impl Handle {
    fn text(&self) -> String {
        match self {
            Self::Primary => "!".to_owned(),
            Self::Secondary => "!!".to_owned(),
            Self::Named(name) => format!("!{}!", name.text()),
        }
    }
}

impl Newline {
    fn text(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
            Self::Nel => "\u{85}",
            Self::LineSeparator => "\u{2028}",
        }
    }
}

/// Whether a node prints as a block collection, which must start on its own line.
fn is_block(node: &Node, depth: usize) -> bool {
    depth < MAX_DEPTH
        && match &node.body {
            Body::BlockSequence(items) => !items.is_empty(),
            Body::BlockMapping(pairs) => !pairs.is_empty(),
            Body::Scalar(_) | Body::Alias(_) | Body::FlowSequence(_) | Body::FlowMapping(_) => {
                false
            }
        }
}

struct Printer {
    output: String,
}

impl Printer {
    fn properties(&mut self, node: &Node) {
        if let Some(anchor) = node.anchor {
            self.output.push('&');
            self.output.push_str(&anchor.text());
            self.output.push(' ');
        }
        if let Some(tag) = &node.tag {
            self.output.push_str(&tag.text());
            self.output.push(' ');
        }
    }

    fn comment(&mut self, comment: Option<&Word>) {
        if let Some(comment) = comment {
            self.output.push_str(" # ");
            self.output.push_str(&comment.text());
        }
    }

    fn newline(&mut self, indent: usize) {
        self.output.push('\n');
        self.output.push_str(&" ".repeat(indent));
    }

    /// Prints a node after its indicator; block collections start on the next line.
    fn node(&mut self, node: &Node, indent: usize, depth: usize, flow: bool) {
        self.properties(node);
        if depth >= MAX_DEPTH {
            self.output.push('x');
            return;
        }
        match &node.body {
            Body::Alias(name) => {
                self.output.push('*');
                self.output.push_str(&name.text());
            }
            Body::Scalar(scalar) => self.scalar(scalar, indent, flow),
            Body::BlockSequence(items) if !flow && !items.is_empty() => {
                for item in items.iter().take(MAX_ITEMS) {
                    self.newline(indent);
                    self.output.push_str("- ");
                    self.node(item, indent + 2, depth + 1, false);
                }
            }
            Body::BlockMapping(pairs) if !flow && !pairs.is_empty() => {
                for pair in pairs.iter().take(MAX_ITEMS) {
                    self.newline(indent);
                    self.block_pair(pair, indent, depth);
                }
            }
            Body::BlockSequence(items) | Body::FlowSequence(items) => {
                self.output.push('[');
                for (index, item) in items.iter().take(MAX_ITEMS).enumerate() {
                    if index != 0 {
                        self.output.push_str(", ");
                    }
                    self.node(item, indent, depth + 1, true);
                }
                self.output.push(']');
            }
            Body::BlockMapping(pairs) | Body::FlowMapping(pairs) => {
                self.output.push('{');
                for (index, pair) in pairs.iter().take(MAX_ITEMS).enumerate() {
                    if index != 0 {
                        self.output.push_str(", ");
                    }
                    if pair.explicit {
                        self.output.push_str("? ");
                    }
                    self.node(&pair.key, indent, depth + 1, true);
                    if let Some(value) = &pair.value {
                        self.output.push_str(": ");
                        self.node(value, indent, depth + 1, true);
                    }
                }
                self.output.push('}');
            }
        }
        if !flow && !is_block(node, depth) {
            self.comment(node.comment.as_ref());
        }
    }

    fn block_pair(&mut self, pair: &Pair, indent: usize, depth: usize) {
        let Pair {
            key,
            value,
            explicit,
        } = pair;
        if *explicit || is_block(key, depth + 1) {
            self.output.push_str("? ");
            self.node(key, indent + 2, depth + 1, false);
            self.newline(indent);
        } else {
            self.node(key, indent, depth + 1, true);
        }
        self.output.push(':');
        if let Some(value) = value {
            self.output.push(' ');
            self.node(value, indent + 2, depth + 1, false);
        }
    }

    fn scalar(&mut self, scalar: &Scalar, indent: usize, flow: bool) {
        let Scalar { style, lines } = scalar;
        let double = matches!(style, Style::Double);
        let lines: Vec<String> = lines
            .iter()
            .take(MAX_LINES)
            .map(|line| line.text(double))
            .collect();
        match style {
            Style::Plain => self
                .output
                .push_str(&lines.join(&format!("\n{}", " ".repeat(indent)))),
            Style::Single => {
                self.output.push('\'');
                self.output.push_str(
                    &lines
                        .iter()
                        .map(|line| line.replace('\'', "''"))
                        .collect::<Vec<_>>()
                        .join(&format!("\n{}", " ".repeat(indent))),
                );
                self.output.push('\'');
            }
            Style::Double => {
                self.output.push('"');
                self.output
                    .push_str(&lines.join(&format!("\n{}", " ".repeat(indent))));
                self.output.push('"');
            }
            Style::Literal(chomp, indicator) | Style::Folded(chomp, indicator) => {
                if flow {
                    self.output.push('"');
                    self.output.push_str(&lines.join(" "));
                    self.output.push('"');
                    return;
                }
                self.output.push(if matches!(style, Style::Literal(..)) {
                    '|'
                } else {
                    '>'
                });
                if let Some(indicator) = indicator {
                    self.output.push(char::from(b'0' + indicator % 10));
                }
                self.output.push_str(match chomp {
                    Chomp::Clip => "",
                    Chomp::Strip => "-",
                    Chomp::Keep => "+",
                });
                for line in &lines {
                    self.newline(if line.is_empty() { 0 } else { indent });
                    self.output.push_str(line);
                }
            }
        }
    }
}

impl Stream {
    /// Prints the stream as YAML bytes.
    #[must_use]
    pub fn print(&self) -> Vec<u8> {
        let mut printer = Printer {
            output: String::new(),
        };
        for (index, document) in self.documents.iter().take(MAX_DOCUMENTS).enumerate() {
            let Document {
                directives,
                explicit_start,
                explicit_end,
                comment,
                root,
            } = document;
            for directive in directives.iter().take(MAX_ITEMS) {
                let line = match directive {
                    Directive::Yaml(major, minor) => format!("%YAML {}.{}\n", major % 3, minor % 3),
                    Directive::Tag(handle, prefix) => {
                        format!("%TAG {} {}\n", handle.text(), prefix.text())
                    }
                    Directive::Reserved(word) => format!("%{}\n", word.text()),
                };
                printer.output.push_str(&line);
            }
            if index != 0 || *explicit_start || !directives.is_empty() {
                printer.output.push_str("---");
                if comment.is_some() {
                    printer.output.push('\n');
                } else if root.as_ref().is_some_and(|root| !is_block(root, 0)) {
                    printer.output.push(' ');
                }
            }
            if let Some(comment) = comment {
                printer.output.push_str("# ");
                printer.output.push_str(&comment.text());
                printer.output.push('\n');
            }
            if let Some(root) = root {
                printer.node(root, 0, 0, false);
            }
            printer.output.push('\n');
            if *explicit_end {
                printer.output.push_str("...\n");
            }
        }
        let mut text = printer.output.trim_start_matches('\n').to_owned();
        if !self.trailing_break {
            text.truncate(text.trim_end_matches('\n').len());
        }
        let text = text.replace('\n', self.newline.text());
        if self.bom {
            format!("\u{feff}{text}").into_bytes()
        } else {
            text.into_bytes()
        }
    }
}
