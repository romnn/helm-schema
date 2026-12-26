//! The lexical languages Helm's string parsers accept, as catalog grammar facts.
//!
//! Each grammar is exact or wider than the Go parser it stands for, never narrower: lowering one may
//! miss an invalid input but never rejects an input the parser accepts.

use super::{CollectionItemSemantics, FunctionSemantics, ParserSemantics};
use helm_schema_core::{GuardValue, ValueLiteral, ValuePattern};

/// Pattern matching any JSON number (scalar that is neither null nor boolean).
#[must_use]
pub(crate) fn number_value_pattern() -> ValuePattern {
    ValuePattern::AllOf(vec![
        ValuePattern::Scalar,
        ValuePattern::Not(Box::new(ValuePattern::Null)),
        ValuePattern::Not(Box::new(ValuePattern::Literal(ValueLiteral::Scalar(
            GuardValue::Bool(true),
        )))),
        ValuePattern::Not(Box::new(ValuePattern::Literal(ValueLiteral::Scalar(
            GuardValue::Bool(false),
        )))),
    ])
}

/// Returns the lexical language required by a strict string parser operand.
///
/// The pattern is a conservative superset of every string accepted by the
/// runtime parser, so lowering it may miss some invalid inputs but never
/// rejects an input solely because the parser accepts a wider spelling.
#[must_use]
pub(crate) fn strict_parser_operand_pattern(
    semantics: FunctionSemantics,
    argument_count: usize,
) -> Option<(usize, ValuePattern)> {
    match semantics.parser {
        // `semverCompare` parses its last operand and `semver` its only one.
        ParserSemantics::Semver if matches!(argument_count, 1 | 2) => Some((
            argument_count - 1,
            helm_schema_ast::semver_version_pattern().clone(),
        )),
        // `time.ParseDuration` overflow-checks each term twice: the raw
        // digit scan caps int64 (~19 significant digits) and the unit
        // scaling caps int64 NANOSECONDS, so a term whose significant
        // integer digits exceed the unit's may-fit count certainly aborts
        // (2562047h fits, 8-digit hour terms cannot). Leading zeros carry
        // no value and stay unbounded, as do fractional digits (the
        // fraction scan drops precision instead of overflowing). Multi-term
        // sums may still overflow inside the bounds; the pattern stays a
        // superset of the accepted language.
        ParserSemantics::Duration if argument_count == 2 => Some((
            0,
            ValuePattern::String {
                pattern: DURATION_PATTERN.to_owned(),
            },
        )),
        // Helm 4.3.3 `mustToDuration` (`pkg/engine/funcs.go:asDuration`) accepts
        // any Go integer/float (in seconds, within ±MaxInt64/1e9) or a string whose
        // `strings.TrimSpace` parses via `time.ParseDuration` or finite
        // `strconv.ParseFloat(..., 64)`. Overflow is widened so the pattern stays a
        // conservative superset of the accepted language.
        ParserSemantics::DurationValue if argument_count == 1 => Some((
            0,
            ValuePattern::AnyOf(vec![
                number_value_pattern(),
                ValuePattern::String {
                    pattern: MUST_TO_DURATION_STRING_PATTERN.to_owned(),
                },
            ]),
        )),
        // Go `url.Parse`'s accepted language, differential-verified against
        // ~900k fuzz candidates plus a fixed battery (zero mismatches and
        // zero widenings against the lenient oracle; the battery is pinned
        // by `url_parse_pattern_matches_the_go_verdicts`). Structure: an
        // authority form (`scheme://…` or `//…`) parses userinfo (ASCII
        // charset, valid escapes), then either a bracketed host — a valid
        // IPv6 literal (netip's language, the F87 enumeration) with an
        // optional nonempty `%25` zone — or a plain host whose raw bytes
        // are Go's host-legal set (`[` forbidden, `]` legal), whose
        // escapes decode only to `%25` or non-ASCII bytes, and whose text
        // after the LAST colon must be digits (the pre-Go-1.26 port rule
        // for every scheme; Go 1.26 hardened http/https to a single
        // colon, so a multi-colon http host is a deliberate cross-version
        // widening). Paths validate escapes, queries stay raw, and
        // fragments validate escapes but accept control characters — Go
        // splits the fragment off before its control-byte check.
        // Non-authority forms: `scheme:` raw opaque text, rooted
        // single-slash paths, and relative references whose first segment
        // is colon-free.
        ParserSemantics::Url if argument_count == 1 => Some((
            0,
            ValuePattern::String {
                pattern: URL_PARSE_PATTERN.to_owned(),
            },
        )),
        _ => None,
    }
}

/// Shared Go `time.ParseDuration` unsigned body (without leading sign or anchors).
macro_rules! go_duration_body {
    () => {
        r"(0|((0*[0-9]{1,19}(\.[0-9]*)?|\.[0-9]+)ns|(0*[0-9]{1,16}(\.[0-9]*)?|\.[0-9]+)(us|µs|μs)|(0*[0-9]{1,13}(\.[0-9]*)?|\.[0-9]+)ms|(0*[0-9]{1,10}(\.[0-9]*)?|\.[0-9]+)s|(0*[0-9]{1,9}(\.[0-9]*)?|\.[0-9]+)m|(0*[0-9]{1,7}(\.[0-9]*)?|\.[0-9]+)h)+)"
    };
}

/// Conservative superset of strings accepted by Go `time.ParseDuration` (`mustDateModify`).
const DURATION_PATTERN: &str = concat!("^[+-]?", go_duration_body!(), "$");

/// Go `unicode.IsSpace` code points trimmed by `strings.TrimSpace`.
macro_rules! go_space {
    () => {
        r"[\t\n\v\f\r \x85\xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}]*"
    };
}

/// Go `strconv.ParseFloat` decimal digit run with underscore rules (`underscoreOK`).
macro_rules! go_dec_digits {
    () => {
        r"[0-9](?:_?[0-9])*"
    };
}

/// Go `strconv.ParseFloat` hexadecimal digit run with underscore rules (`underscoreOK`).
macro_rules! go_hex_digits {
    () => {
        r"[0-9A-Fa-f](?:_?[0-9A-Fa-f])*"
    };
}

/// Conservative superset of strings accepted by Helm 4.3.3's `asDuration` (`strings.TrimSpace`
/// followed by `time.ParseDuration` or finite `strconv.ParseFloat(..., 64)`).
const MUST_TO_DURATION_STRING_PATTERN: &str = concat!(
    "^",
    go_space!(),
    "[+-]?(?:",
    go_duration_body!(),
    r"|(?:(?:",
    go_dec_digits!(),
    r"(?:\.(?:",
    go_dec_digits!(),
    r")?)?|\.",
    go_dec_digits!(),
    r")(?:[eE][+-]?",
    go_dec_digits!(),
    r")?|0[xX](?:_?",
    go_hex_digits!(),
    r"(?:\.(?:",
    go_hex_digits!(),
    r")?)?|\.",
    go_hex_digits!(),
    r")[pP][+-]?",
    go_dec_digits!(),
    r"))",
    go_space!(),
    "$",
);

macro_rules! ipv4_pattern {
    () => {
        concat!(
            r"((25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])\.){3}",
            "(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])"
        )
    };
}

/// The IPv6 textual language of `net.ParseIP`/`netip.ParseAddr` (no
/// zone), shared by the certificate ip-list items and `urlParse` bracket
/// hosts: 1-4 hex digits per group, at most one `::` expanding at least
/// one zero group, an embedded dotted quad only as the final 4 bytes. The
/// v4-embedded arms enumerate the group splits because a regex cannot
/// count the 8-group budget globally.
macro_rules! ipv6_pattern {
    () => {
        concat!(
            "([0-9A-Fa-f]{1,4}:){7}[0-9A-Fa-f]{1,4}",
            "|([0-9A-Fa-f]{1,4}:){1,7}:",
            "|([0-9A-Fa-f]{1,4}:){1,6}:[0-9A-Fa-f]{1,4}",
            "|([0-9A-Fa-f]{1,4}:){1,5}(:[0-9A-Fa-f]{1,4}){1,2}",
            "|([0-9A-Fa-f]{1,4}:){1,4}(:[0-9A-Fa-f]{1,4}){1,3}",
            "|([0-9A-Fa-f]{1,4}:){1,3}(:[0-9A-Fa-f]{1,4}){1,4}",
            "|([0-9A-Fa-f]{1,4}:){1,2}(:[0-9A-Fa-f]{1,4}){1,5}",
            "|[0-9A-Fa-f]{1,4}:(:[0-9A-Fa-f]{1,4}){1,6}",
            "|:(:[0-9A-Fa-f]{1,4}){1,7}",
            "|::",
            "|([0-9A-Fa-f]{1,4}:){6}",
            ipv4_pattern!(),
            "|::([0-9A-Fa-f]{1,4}:){0,5}",
            ipv4_pattern!(),
            "|([0-9A-Fa-f]{1,4}:){1}:([0-9A-Fa-f]{1,4}:){0,4}",
            ipv4_pattern!(),
            "|([0-9A-Fa-f]{1,4}:){2}:([0-9A-Fa-f]{1,4}:){0,3}",
            ipv4_pattern!(),
            "|([0-9A-Fa-f]{1,4}:){3}:([0-9A-Fa-f]{1,4}:){0,2}",
            ipv4_pattern!(),
            "|([0-9A-Fa-f]{1,4}:){4}:([0-9A-Fa-f]{1,4}:){0,1}",
            ipv4_pattern!(),
            "|([0-9A-Fa-f]{1,4}:){5}:",
            ipv4_pattern!()
        )
    };
}

/// Raw host-legal bytes (Go's unescaped host set: `[` forbidden, `]`
/// legal, non-ASCII free) as one negated ASCII class so Kleene-factored
/// runs pass Go/ECMA-262 surrogate portability.
macro_rules! url_host_raw {
    () => {
        r"[^\x00-\x20#%/:?@\[\\^\x60{-}\x7F]"
    };
}
/// Same as [`url_host_raw`] plus `:` for multi-colon hosts under the
/// pre-Go-1.26 last-colon port rule.
macro_rules! url_host_raw_colon {
    () => {
        r"[^\x00-\x20#%/?@\[\\^\x60{-}\x7F]"
    };
}
/// Host escapes accepted by Go `url.Parse`: `%25` and non-ASCII byte
/// encodings.
macro_rules! url_host_esc {
    () => {
        "(?:%25|%[89A-Fa-f][0-9A-Fa-f])"
    };
}
/// Path body with validated escapes (Kleene-factored for surrogate safety).
macro_rules! url_path_tail {
    () => {
        r"[^\x00-\x1F\x7F%?#]*(?:%[0-9A-Fa-f]{2}[^\x00-\x1F\x7F%?#]*)*"
    };
}
/// Query (raw text) and fragment (escapes validated, control bytes legal
/// — Go splits the fragment off before its control-character check).
macro_rules! url_query_fragment {
    () => {
        r"(?:\?[^\x00-\x1F\x7F#]*)?(?:#[^%]*(?:%[0-9A-Fa-f]{2}[^%]*)*)?"
    };
}
/// A rooted single-slash path: the body must not begin with a second `/`
/// (that spelling is the authority form). Escapes validate.
macro_rules! url_rooted {
    () => {
        concat!(
            r"/(?:(?:[^\x00-\x1F\x7F%/?#]+|%[0-9A-Fa-f]{2})",
            url_path_tail!(),
            ")?"
        )
    };
}
/// Userinfo, then a bracketed IPv6 (optional `%25` zone) or a plain host
/// under the last-colon port rule: with any colon present the text after
/// the last one must be digits; colon-free hosts are free.
macro_rules! url_authority {
    () => {
        concat!(
            r"(?:(?:[A-Za-z0-9._~!$&'()*+,;=:@\-]|%[0-9A-Fa-f]{2})*@)?",
            r"(?:\[(?:",
            ipv6_pattern!(),
            r")(?:%25(?:[^\x00-\x1F\x7F%/?#\]]+|%[0-9A-Fa-f]{2}[^\x00-\x1F\x7F%/?#\]]*)(?:%[0-9A-Fa-f]{2}[^\x00-\x1F\x7F%/?#\]]*)*)?\](?::[0-9]*)?",
            "|(?:",
            url_host_raw_colon!(),
            "*(?:",
            url_host_esc!(),
            url_host_raw_colon!(),
            "*)*:[0-9]*|",
            url_host_raw!(),
            "*(?:",
            url_host_esc!(),
            url_host_raw!(),
            "*)*))"
        )
    };
}
/// The optional path/query/fragment after an authority.
macro_rules! url_authority_tail {
    () => {
        concat!("(?:/", url_path_tail!(), ")?", url_query_fragment!())
    };
}

const URL_PARSE_PATTERN: &str = concat!(
    "^(?:",
    r"(?:[A-Za-z][A-Za-z0-9+.\-]*:)?//",
    url_authority!(),
    url_authority_tail!(),
    r"|[A-Za-z][A-Za-z0-9+.\-]*:(?:[^\x00-\x1F\x7F/?#]+[^\x00-\x1F\x7F?#]*|",
    url_rooted!(),
    ")?",
    url_query_fragment!(),
    r"|(?:[^\x00-\x1F\x7F%:/?#]+|%[0-9A-Fa-f]{2}[^\x00-\x1F\x7F%:/?#]*)(?:%[0-9A-Fa-f]{2}[^\x00-\x1F\x7F%:/?#]*)*(?:/",
    url_path_tail!(),
    ")?",
    url_query_fragment!(),
    "|",
    url_rooted!(),
    url_query_fragment!(),
    "|",
    url_query_fragment!(),
    ")$",
);

/// Returns the lexical language required of every ITEM of a strict
/// collection operand, keyed by the zero-based operand index.
///
/// Like [`strict_parser_operand_pattern`], the pattern is a conservative
/// superset of every string the runtime parser accepts, so lowering it may
/// miss some invalid inputs but never rejects one the parser accepts.
#[must_use]
pub(crate) fn strict_collection_item_pattern(
    semantics: FunctionSemantics,
    index: usize,
) -> Option<&'static str> {
    match (semantics.collection_items, index) {
        // genSignedCert/genSelfSignedCert pass every ip-list entry through
        // net.ParseIP and abort rendering on nil. The pattern is the
        // parser's EXACT accepted language (fuzz-differentialed against
        // `net.ParseIP`): dotted-quad IPv4 without leading zeros, plus the
        // shared IPv6 enumeration (no zone suffix — ParseIP rejects them).
        (CollectionItemSemantics::CertificateIpList, 1) => {
            Some(concat!("^(", ipv4_pattern!(), "|", ipv6_pattern!(), ")$",))
        }
        // The alternate DNS SAN list requires every entry to be a Go string.
        (CollectionItemSemantics::CertificateIpList, 2) => Some(""),
        _ => None,
    }
}
