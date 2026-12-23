//! Where a schema states claims rather than tests.
//!
//! A validator reports a failed claim at the value that fails it, so the spelling of a claim
//! decides which path a user reads. A test only yields a verdict: `if` conditions, negations and
//! the arms of `anyOf` report nothing of their own.

use ahash::AHashSet;
use serde_json::Value;

/// Whether a schema's failures are reported at the values that fail it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Position {
    Claim,
    Test,
}

/// The references of all definitions that the document root reaches without passing a test.
pub(super) fn claimed_definitions(schema: &Value) -> AHashSet<String> {
    let mut claimed = AHashSet::new();
    let mut pending = vec![schema];
    while let Some(claim) = pending.pop() {
        if let Some(reference) = claim.get("$ref").and_then(Value::as_str)
            && claimed.insert(reference.to_owned())
            && let Some(definition) = reference
                .strip_prefix('#')
                .and_then(|pointer| schema.pointer(pointer))
        {
            pending.push(definition);
        }
        visit_claims(claim, &mut |child| pending.push(child));
    }
    claimed
}

/// Visits the direct parts of a claim that are claims too, about this value or about one below.
fn visit_claims<'a>(claim: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    let Some(object) = claim.as_object() else {
        return;
    };
    for (keyword, value) in object {
        match keyword.as_str() {
            "if" | "not" | "anyOf" | "oneOf" | "contains" | "definitions" | "$defs" => {}
            "properties" | "patternProperties" | "dependencies" => {
                value
                    .as_object()
                    .into_iter()
                    .flat_map(|map| map.values())
                    .for_each(&mut *visit);
            }
            _ => match value {
                Value::Object(_) => visit(value),
                Value::Array(parts) => parts
                    .iter()
                    .filter(|part| part.is_object())
                    .for_each(&mut *visit),
                _ => {}
            },
        }
    }
}

/// Whether a failure of `claim` can be reported below the value it is about.
/// `below` answers for the references that are already known.
pub(super) fn reports_below(claim: &Value, below: &AHashSet<String>) -> bool {
    let Some(object) = claim.as_object() else {
        return false;
    };
    object
        .iter()
        .any(|(keyword, value)| match keyword.as_str() {
            "$ref" => value
                .as_str()
                .is_some_and(|reference| below.contains(reference)),
            "then" | "else" => reports_below(value, below),
            "allOf" => value
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| reports_below(part, below))),
            "properties" | "patternProperties" => value.as_object().is_some_and(|parts| {
                parts
                    .values()
                    .any(|part| !crate::compact_draft07::is_true_schema(part))
            }),
            "items" | "additionalItems" | "additionalProperties" => {
                value.is_object() || value.is_array()
            }
            _ => false,
        })
}
