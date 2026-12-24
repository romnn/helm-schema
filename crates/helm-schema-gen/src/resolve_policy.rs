use serde_json::Value;

use helm_schema_core::{
    ConditionalGuard, ConditionalPathOverlay, ContractValuePathFacts, GuardValue, ValueKind,
    ValuesPath,
};
use serde_yaml::Value as YamlValue;

use crate::condition_encoding::{
    HELM_TRUTHY_DEFINITION_NAME, evaluate_guard_set_on_values, helm_truthy_definition_schema,
    value_references_helm_truthy,
};
use crate::foreign_schema::ForeignSchemaRestriction;
use crate::generation_decisions::{
    ChannelAdjustment, ChannelDisposition, DropReason, FalsyEscapeReason, MergeBase,
    NullAdmissionReason, PolicyEvaluation, PolicyRule,
};
use crate::merge::{merge_schema_list, merge_two_schemas, union_schema_list};
use crate::path_schema::{merge_explicit_empty_placeholder, open_fragment_values_schema};
use crate::schema_model::{
    add_null_schema, empty_schema, empty_string_schema, guard_value_to_json, is_annotation_keyword,
    is_declared_object_schema, is_empty_schema, is_object_or_array_schema,
    is_open_string_map_schema, is_scalar_like_schema, is_scalar_schema, scalar_union_schema,
    schema_allows_type, schema_permits_empty_string, schema_type, type_schema,
};
use crate::schema_node::SchemaNode;
use crate::schema_node::is_placeholder_fragment_object_schema;
use crate::values_yaml::yaml_value_at_values_path;
use crate::values_yaml::{ValuesYamlPathFacts, declared_shape_alone};

/// A pattern for the texts whose plain scalar is one of `$token`: the parser drops the white space
/// around the scalar and a comment behind it.
macro_rules! plain_scalar_token {
    ($token:expr) => {
        concat!(r"^[ \t]*(", $token, r")([ \t]+(#.*)?)?$")
    };
}

/// Strings spelling an implicit YAML NULL token (including the empty
/// string) in a bare plain-scalar position.
pub(crate) const PLAIN_SCALAR_NULL_TOKEN_PATTERN: &str =
    plain_scalar_token!(r"|~|null|Null|NULL|#.*");
/// Strings spelling an implicit YAML BOOLEAN token in a bare plain-scalar
/// position (the YAML 1.1 set Helm's renderer round-trips through).
pub(crate) const PLAIN_SCALAR_BOOL_TOKEN_PATTERN: &str = plain_scalar_token!(
    r"true|True|TRUE|false|False|FALSE|yes|Yes|YES|no|No|NO|on|On|ON|off|Off|OFF|y|Y|n|N"
);

// The numeric token grammars below are derived from go-yaml v2's `resolve()`,
// the YAML 1.1 resolver Helm's manifest consumers inherit through
// `sigs.k8s.io/yaml`. A plain scalar starting with a sign or digit has every
// underscore stripped, then reads as a base-detecting integer
// (`strconv.ParseInt`/`ParseUint` with base 0: decimal, `0x` hex, `0b`
// binary, `0o`/leading-zero octal) or a decimal float
// (`yamlStyleFloat` + `ParseFloat`); a scalar starting with `.` reads as a
// bare `ParseFloat` without underscore stripping. On any parse error —
// including float64 overflow — the token falls back to a plain string.
//
// Exclusion alternates must be PROVABLY numeric (over-excluding falsely
// rejects strings that stay strings), so digit counts are bounded far below
// the float64 overflow cliff and exotic residue (100+-digit mantissas,
// exponents of 100 and more) is deliberately left unexcluded.

macro_rules! radix_number {
    () => {
        r"([+-]_*)?0_*([xX]_*[0-9a-fA-F][0-9a-fA-F_]{0,14}|[bB]_*[01][01_]{0,61}|[oO]_*[0-7][0-7_]{0,19})"
    };
}

/// An exponent below 100 in a token whose underscores the resolver strips.
macro_rules! stripped_exponent {
    () => {
        r"[eE]_*[+-]?[0_]*([0-9]_*){1,2}"
    };
}

macro_rules! decimal_number {
    () => {
        concat!(
            r"([+-]_*)?[0-9][0-9_]{0,50}(\.[0-9_]{0,50})?(",
            stripped_exponent!(),
            r")?|[+-]_*\._*[0-9][0-9_]{0,50}(",
            stripped_exponent!(),
            r")?|\.[0-9]{1,50}([eE][+-]?[0-9]{1,2})?"
        )
    };
}

/// Sign/digit-led tokens the resolver provably reads as decimal numbers,
/// after global underscore stripping. Covers integers ("`1_000`"), leading-zero
/// float fallbacks ("09"), trailing-dot floats ("1."), exponent forms
/// ("1e99", bounded so overflow never reaches the claim), and sign-led leading-dot floats ("-.5"). An unsigned leading
/// underscore stays a string (the resolver never enters its numeric path).
const PLAIN_SCALAR_DECIMAL_NUMBER_TOKEN_PATTERN: &str = plain_scalar_token!(decimal_number!());
/// The exact special-float table entries: signed infinities and UNSIGNED
/// NaNs only — "+.nan" is absent from the resolver table and stays a string.
pub(crate) const PLAIN_SCALAR_SPECIAL_FLOAT_TOKEN_PATTERN: &str =
    plain_scalar_token!(r"[+-]?\.(inf|Inf|INF)|\.(nan|NaN|NAN)");
/// Tokens an INTEGER manifest slot accepts: spellings the resolver reads as a
/// number that has or may have an integral value, which marshals to a plain JSON
/// integer downstream. That is every whole decimal ("08", whose octal read fails,
/// is the float 8), every bounded radix literal, a fraction of zeros ("1.") and
/// every exponent form ("1e3" is 1000).
const PLAIN_SCALAR_INTEGER_SLOT_TOKEN_PATTERN: &str = plain_scalar_token!(concat!(
    radix_number!(),
    r"|([+-]_*)?[0-9][0-9_]{0,50}(\.[0_]{0,50}|(\.[0-9_]{0,50})?",
    stripped_exponent!(),
    r")?|[+-]_*\._*[0-9][0-9_]{0,50}",
    stripped_exponent!(),
    r"|\.[0-9]{1,50}[eE][+-]?[0-9]{1,2}",
));
/// Tokens the resolver provably reads as any numeric tag with a
/// JSON-representable value: the integer lane plus the decimal float lanes.
/// Infinities and NaNs are excluded — they have no JSON encoding, so a
/// number slot never accepts them downstream.
pub(crate) const PLAIN_SCALAR_NUMBER_TOKEN_PATTERN: &str =
    plain_scalar_token!(concat!(radix_number!(), "|", decimal_number!()));

/// Generator-side policy for lowering semantic value uses into schema evidence.
///
/// Decisions about provider-schema domains and guard-derived constraints live
/// here rather than being spread across root-schema construction.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ResolvePolicy;

/// One resolve-policy run: the resolved schema and the decisions it took.
#[derive(Clone)]
pub(crate) struct PolicyOutcome {
    pub(crate) schema: Value,
    pub(crate) evaluation: PolicyEvaluation,
}

/// Structural facts for one `.Values.*` path.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ValuePathSchemaFacts {
    pub(crate) contract: ContractValuePathFacts,
    pub(crate) values_yaml: ValuesYamlPathFacts,
}

impl ValuePathSchemaFacts {
    pub(crate) fn new(contract: ContractValuePathFacts, values_yaml: ValuesYamlPathFacts) -> Self {
        Self {
            contract,
            values_yaml,
        }
    }

    fn has_explicit_null_scalar_default(
        self,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
    ) -> bool {
        self.values_yaml.is_explicit_null
            && (is_scalar_like_schema(guard_predicate_schema)
                || (!self.contract.has_render_use && is_scalar_like_schema(type_hint_schema)))
    }

    fn accepts_null_default(
        self,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
    ) -> bool {
        self.contract.is_nullable
            || self.has_explicit_null_scalar_default(type_hint_schema, guard_predicate_schema)
    }

    fn preserve_explicit_null_default(
        self,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
    ) -> bool {
        self.values_yaml.is_explicit_null
            && self.accepts_null_default(type_hint_schema, guard_predicate_schema)
    }

    fn preserve_empty_string_fallback(
        self,
        provider_schema: &Value,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
    ) -> bool {
        self.values_yaml.is_empty_string
            && ((self.contract.has_render_use
                && self.contract.all_render_uses_self_guarded.holds())
                || schema_allows_type(provider_schema, "string")
                || is_scalar_like_schema(type_hint_schema)
                || is_scalar_like_schema(guard_predicate_schema))
    }

    fn empty_map_placeholder_has_structural_object_use(self, provider_schema: &Value) -> bool {
        self.values_yaml.is_empty_map
            && !self.contract.used_as_serialized
            && (self.contract.has_self_range_guard_render_use
                || self.contract.used_as_yaml_serialized
                || (schema_allows_type(provider_schema, "object")
                    && (self.contract.used_as_fragment
                        || (self.contract.has_render_use
                            && self.contract.all_render_uses_self_guarded.holds()))))
    }
}

/// Inputs for one value-path schema decision.
///
/// These are the evidence streams collected for a single `.Values.*` path
/// before the policy decides which schemas to prefer, merge, or preserve.
#[cfg(test)]
pub(crate) enum ValuePathSchemaInputs {
    Complete {
        facts: ValuePathSchemaFacts,
        provider_schema: SchemaNode,
        values_yaml_schema: SchemaNode,
        guard_predicate_schema: SchemaNode,
        type_hint_schema: SchemaNode,
        /// Branch-scoped hints: they may only WIDEN an otherwise-typed base
        /// (add accepted alternatives), never stand alone as its typing —
        /// `allOf` branches can narrow but never re-widen a base.
        guarded_type_hint_schema: SchemaNode,
        /// Hints from literal `default`/`coalesce` fallbacks: they type only the
        /// truthy arm of the path, so when they are the path's only typing the
        /// base must keep the whole Helm-falsy set open beside them.
        fallback_type_hint_schema: SchemaNode,
    },
}

/// Raw JSON Schema inputs for one value-path policy run.
pub(crate) struct ValuePathSchemaValues {
    pub(crate) facts: ValuePathSchemaFacts,
    pub(crate) provider_schema: Value,
    pub(crate) values_yaml_schema: Value,
    pub(crate) guard_predicate_schema: Value,
    pub(crate) type_hint_schema: Value,
    pub(crate) guarded_type_hint_schema: Value,
    pub(crate) fallback_type_hint_schema: Value,
}

struct MergedValuePathInputs {
    facts: ValuePathSchemaFacts,
    provider_schema: Value,
    values_yaml_schema: Value,
    guard_predicate_schema: Value,
    type_hint_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ProviderValueUsePolicy {
    kind: ValueKind,
    text_preimage: Option<helm_schema_core::TextPreimage>,
    stringified: bool,
    plain_scalar_placement: helm_schema_core::PlainScalarPlacement,
    is_self_range_collection: bool,
    template_supplied_member_keys: std::collections::BTreeSet<String>,
    split_segment: Option<helm_schema_core::SplitSegmentUse>,
    omitted_members: std::collections::BTreeMap<String, Vec<ConditionalGuard>>,
}

impl ProviderValueUsePolicy {
    pub(crate) fn new(
        kind: ValueKind,
        stringified: bool,
        is_self_range_collection: bool,
        template_supplied_member_keys: std::collections::BTreeSet<String>,
        split_segment: Option<helm_schema_core::SplitSegmentUse>,
        omitted_members: std::collections::BTreeMap<String, Vec<ConditionalGuard>>,
    ) -> Self {
        Self {
            kind,
            text_preimage: None,
            stringified,
            plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
            is_self_range_collection,
            template_supplied_member_keys,
            split_segment,
            omitted_members,
        }
    }

    fn spliced_members(&self) -> SplicedMembers<'_> {
        SplicedMembers {
            supplied: &self.template_supplied_member_keys,
            omitted: &self.omitted_members,
        }
    }

    pub(crate) fn with_text_preimage(
        mut self,
        preimage: Option<helm_schema_core::TextPreimage>,
    ) -> Self {
        self.text_preimage = preimage;
        self
    }

    pub(crate) fn with_plain_scalar_placement(
        mut self,
        placement: helm_schema_core::PlainScalarPlacement,
    ) -> Self {
        self.plain_scalar_placement = placement;
        self
    }
}

impl ResolvePolicy {
    pub(crate) fn provider_schema_for_value_use(
        schema: &Value,
        policy: &ProviderValueUsePolicy,
    ) -> Option<Value> {
        // Go-formatted containers and serialized YAML payloads can escape or empty the slot.
        // Their preimage needs the same spelling/containment bound even at a forbidden slot.
        if schema == &Value::Bool(false)
            && !matches!(
                policy.kind,
                ValueKind::GoFormattedMap
                    | ValueKind::GoFormattedSequence
                    | ValueKind::YamlSerialized
            )
        {
            return Some(Value::Bool(false));
        }
        if let Some(preimage) = &policy.text_preimage {
            let spelling = plain_scalar_provider_preimage(schema.clone());
            return Some(preimage.schema_preimage(&spelling));
        }
        match policy.kind {
            ValueKind::GoFormattedMap | ValueKind::GoFormattedSequence => Some(
                go_format::top_type_preimage(schema, policy.kind, policy.plain_scalar_placement),
            ),
            // `toYaml` accepts every input kind and preserves that kind in the rendered YAML
            // value only where the serialization is contained, so a typed provider sink
            // projects back through containment. Opaque fragment output does not provide that
            // identity guarantee; only a sequence placement is structurally load-bearing there.
            ValueKind::YamlSerialized => Some(scalar_preimage::serialized_yaml_provider_preimage(
                policy.spliced_members().necessary(schema.clone()),
            )),
            // A self-ranged FRAGMENT use renders loop-body ITEMS derived
            // from the members, so the slot's item schema types the
            // rendered items, never the source's members: rangeability
            // (array or map) is the only sound projection (traefik's
            // resourceAttributes flag loops reassembled through the
            // pod-template roundtrip).
            ValueKind::Fragment if policy.is_self_range_collection => {
                schema_allows_type(schema, "array")
                    .then(|| crate::schema_model::type_union_schema(["array", "object"]))
            }
            ValueKind::Fragment => schema_allows_type(schema, "array").then(|| schema.clone()),
            ValueKind::PartialScalar
            | ValueKind::Serialized
            | ValueKind::WidenedDependency
            | ValueKind::WidenedRegion => None,
            ValueKind::Scalar if policy.is_self_range_collection => {
                ForeignSchemaRestriction::ScalarCollection.apply(schema.clone())
            }
            // The slot observes ONE separator-delimited segment of the raw
            // string, so the preimage constrains that segment instead of the
            // whole spelling.
            ValueKind::Scalar if policy.split_segment.is_some() => policy
                .split_segment
                .as_ref()
                .and_then(|segment| split_segment_provider_preimage(schema, segment)),
            ValueKind::Scalar if policy.stringified => {
                Some(stringified_plain_scalar_provider_preimage(schema.clone()))
            }
            ValueKind::Scalar => ForeignSchemaRestriction::Scalar
                .apply(schema.clone())
                .map(plain_scalar_provider_preimage),
        }
    }

    pub(crate) fn provider_mapping_key_preimage(
        schema: &Value,
        policy: &ProviderValueUsePolicy,
    ) -> Option<Value> {
        // A bare token can be an alternate YAML spelling or start another construct.
        // A complete Sprig quote preserves printable ASCII except for Helm's nil-marker stripping.
        let proven_spelling = match policy.kind {
            ValueKind::Scalar => serde_json::json!({
                "pattern": r"^[A-Za-z_]",
                "not": {"anyOf": [
                    {"pattern": r"[^A-Za-z0-9_.-]"},
                    {"pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN},
                    {"pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN},
                ]},
            }),
            ValueKind::Serialized => serde_json::json!({
                "not": {"pattern": r"[^\x20-\x7e]|<no value>"},
            }),
            ValueKind::PartialScalar
            | ValueKind::Fragment
            | ValueKind::YamlSerialized
            | ValueKind::WidenedDependency
            | ValueKind::WidenedRegion
            | ValueKind::GoFormattedMap
            | ValueKind::GoFormattedSequence => return None,
        };
        let projected = serde_json::json!({
            "not": {
                "type": "string",
                "allOf": [proven_spelling, {"not": schema}],
            },
        });
        Some(match &policy.text_preimage {
            Some(relation) => relation.schema_preimage(&projected),
            None => projected,
        })
    }

    pub(crate) fn guard_predicate_schema(
        value_path: &str,
        predicate: &ConditionalGuard,
    ) -> Option<Value> {
        let value_path = ValuesPath::parse(value_path);
        match predicate {
            ConditionalGuard::Eq { path, value } if path == &value_path => {
                if matches!(value, GuardValue::Null) {
                    return Some(empty_schema());
                }
                let value = guard_value_to_json(value)?;
                let value_type = schema_type_for_guard_value(&value)?;
                Some(
                    SchemaNode::any_of(vec![
                        SchemaNode::enum_values(vec![value]),
                        SchemaNode::type_named(value_type),
                        SchemaNode::type_named("null"),
                    ])
                    .into_value(),
                )
            }
            ConditionalGuard::TypeIs { path, schema_type } if path == &value_path => {
                match schema_type.as_str() {
                    "array" | "boolean" | "integer" | "number" | "object" | "string" => {
                        Some(type_schema(schema_type))
                    }
                    _ => None,
                }
            }
            ConditionalGuard::Validity(_)
            | ConditionalGuard::Decision(_)
            | ConditionalGuard::Requirement(_)
            | ConditionalGuard::Truthy { .. }
            | ConditionalGuard::With { .. }
            | ConditionalGuard::Eq { .. }
            | ConditionalGuard::NotEq { .. }
            | ConditionalGuard::Absent { .. }
            | ConditionalGuard::ContainsMemberEquals { .. }
            | ConditionalGuard::ContainsTruthyMember { .. }
            | ConditionalGuard::ContainsEquals { .. }
            | ConditionalGuard::TypeIs { .. }
            | ConditionalGuard::MatchesPattern { .. }
            | ConditionalGuard::MatchesValue {
                path: _,
                pattern: _,
            }
            | ConditionalGuard::CollectionPattern {
                path: _,
                domain: _,
                quantifier: _,
                pattern: _,
            }
            | ConditionalGuard::IntGt { .. }
            | ConditionalGuard::IntLt { .. }
            | ConditionalGuard::HasKey { .. }
            | ConditionalGuard::AtMostOneMember { .. }
            | ConditionalGuard::MinMembers { .. }
            | ConditionalGuard::Not(_)
            | ConditionalGuard::AllOf(_)
            | ConditionalGuard::AnyOf(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn resolve_schema_for_value_path(input: ValuePathSchemaInputs) -> PolicyOutcome {
        let ValuePathSchemaInputs::Complete {
            facts,
            provider_schema,
            values_yaml_schema,
            guard_predicate_schema,
            type_hint_schema,
            guarded_type_hint_schema,
            fallback_type_hint_schema,
        } = input;
        Self::resolve_schema_for_value_path_values(ValuePathSchemaValues {
            facts,
            provider_schema: provider_schema.into_value(),
            values_yaml_schema: values_yaml_schema.into_value(),
            guard_predicate_schema: guard_predicate_schema.into_value(),
            type_hint_schema: type_hint_schema.into_value(),
            guarded_type_hint_schema: guarded_type_hint_schema.into_value(),
            fallback_type_hint_schema: fallback_type_hint_schema.into_value(),
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
    )]
    pub(crate) fn resolve_schema_for_value_path_values(
        input: ValuePathSchemaValues,
    ) -> PolicyOutcome {
        let ValuePathSchemaValues {
            facts,
            provider_schema,
            values_yaml_schema,
            guard_predicate_schema,
            type_hint_schema,
            guarded_type_hint_schema,
            fallback_type_hint_schema,
        } = input;
        let mut provider = ChannelDisposition::input(&provider_schema);
        let mut declared_default = ChannelDisposition::input(&values_yaml_schema);
        let mut guard_domain = ChannelDisposition::input(&guard_predicate_schema);
        let type_hints = ChannelDisposition::input(&type_hint_schema);
        let mut guarded_type_hints = ChannelDisposition::widening_input(&guarded_type_hint_schema);
        let mut fallback_type_hints = ChannelDisposition::input(&fallback_type_hint_schema);
        let mut rules = Vec::new();
        // A literal fallback documents intent, not a contract: like the
        // declared default, its type must not narrow a path that some
        // serializing or totally-formatting render provably tolerates any
        // input at (flux2's `--log-level={{ .Values.logLevel |
        // default "info" }}` embeds every value kind as argument text).
        let fallback_type_hint_schema = if facts.contract.used_as_serialized {
            fallback_type_hints.discard(DropReason::SerializedRender);
            empty_schema()
        } else {
            fallback_type_hint_schema
        };
        // A fallback hint types only the truthy arm: every Helm-empty input
        // takes the literal fallback and renders, so when NO independent
        // channel types the path (a provider slot, a guard comparison, a
        // runtime string contract, or an ordinary hint), the merged base
        // must keep the whole Helm-falsy set open beside the hinted type
        // (cilium `default "1.8" .Values.upgradeCompatibility`).
        let fallback_hint_only_typing = !is_empty_schema(&fallback_type_hint_schema)
            && is_empty_schema(&type_hint_schema)
            && is_empty_schema(&provider_schema)
            && is_empty_schema(&guard_predicate_schema);
        // Inside the merge pipeline the fallback hint behaves like an
        // ordinary hint; only the falsy escape below distinguishes it.
        let type_hint_schema = merge_two_schemas(type_hint_schema, fallback_type_hint_schema);
        // A serialized or totally-stringified render accepts any input
        // type, so the chart provably tolerates anything at this path in
        // the states where that use is live. The declared default then
        // documents intent without narrowing. Real contracts from OTHER
        // uses (provider sinks on their own rows, string-transform hints,
        // guard schemas) still apply below: one stringified occurrence must
        // not erase an independent stricter consumer. Merge-layer provider
        // typing likewise lives on its selected, unshadowed arms; the
        // declared type must not duplicate that sink contract path-wide.
        let control_only_without_contract = !facts.contract.has_non_control_use
            && !facts.contract.has_referenced_descendants
            && !facts.contract.has_item_descendants
            && !facts.contract.has_structured_item_descendants
            && is_empty_schema(&provider_schema)
            && is_empty_schema(&type_hint_schema)
            && is_empty_schema(&guarded_type_hint_schema);
        let values_yaml_schema = if control_only_without_contract {
            declared_default.discard(DropReason::ControlOnlyWithoutContract);
            empty_schema()
        } else if facts.contract.used_as_serialized {
            declared_default.discard(DropReason::SerializedRender);
            empty_schema()
        } else if facts.contract.is_partial_scalar_value_path
            && is_scalar_schema(&values_yaml_schema)
        {
            // A scalar spliced into a partial string slot (`-v={{ x }}`)
            // prints ANY scalar; the declared default's type is intent,
            // not a constraint, so it widens to the scalar union. Real
            // contracts from other uses still apply below.
            declared_default.adjust(ChannelAdjustment::WidenedToScalarUnion);
            scalar_union_schema()
        } else {
            values_yaml_schema
        };
        // The same argument defers guard-derived typing on serialized
        // paths: a `typeIs "string"` guard partitions branches, and a
        // serialized sibling branch proves the complement renders too, so
        // the guard's type may only WIDEN an otherwise-typed base below —
        // never stand alone as its typing.
        // A guard records a domain the chart knows how to dispatch, not an
        // escape from another consumer. When any occurrence renders
        // unconditionally, that occurrence's contract applies to every
        // input and the guarded alternative cannot widen it. Paths whose
        // uses are all conditional still use the guard domain to replace a
        // declared fallback shape in the selected arm.
        let mut guard_predicate_schema = if facts.contract.has_unconditional_render_use {
            guard_domain.discard(DropReason::UnconditionalRenderUse);
            empty_schema()
        } else {
            guard_predicate_schema
        };
        // A branch can inspect a value without consuming it. Its dispatch domain
        // can widen an independent contract, even when only a descendant is consumed.
        let deferred_guard_schema =
            if facts.contract.used_as_serialized || !facts.contract.has_non_control_use {
                guard_domain.defer_to_widening();
                std::mem::replace(&mut guard_predicate_schema, empty_schema())
            } else {
                empty_schema()
            };
        let preserve_explicit_null_default_by_contract =
            facts.preserve_explicit_null_default(&type_hint_schema, &guard_predicate_schema);
        let preserve_empty_string_fallback = facts.preserve_empty_string_fallback(
            &provider_schema,
            &type_hint_schema,
            &guard_predicate_schema,
        );
        let values_yaml_schema = Self::adjust_values_yaml_schema_for_value_path(
            values_yaml_schema,
            facts,
            &provider_schema,
            &mut declared_default,
        );
        let provider_schema = Self::adjust_provider_schema_for_value_path(
            facts,
            provider_schema,
            &values_yaml_schema,
            &type_hint_schema,
            &guard_predicate_schema,
            &mut provider,
        );
        let preserve_common_plain_string =
            schema_covers_strict_plain_scalar_string(&provider_schema);
        let partial_scalar_schema = Self::partial_scalar_schema_for_value_path(
            facts,
            &provider_schema,
            &type_hint_schema,
            &guard_predicate_schema,
        );
        if !is_empty_schema(&partial_scalar_schema) {
            rules.push(PolicyRule::PartialScalarDomain);
        }
        let guard_predicate_schema =
            merge_schema_list(vec![guard_predicate_schema, partial_scalar_schema]);
        let (merged, merge_base) = Self::resolve_merged_schema_for_value_path(
            MergedValuePathInputs {
                facts,
                provider_schema,
                values_yaml_schema,
                guard_predicate_schema,
                type_hint_schema,
            },
            preserve_empty_string_fallback,
        );
        let merged =
            if preserve_common_plain_string && !schema_covers_strict_plain_scalar_string(&merged) {
                rules.push(PolicyRule::PlainStringPreserved);
                union_schema_list(vec![merged, strict_plain_scalar_string_schema()])
            } else {
                merged
            };
        let widening_schema = merge_two_schemas(guarded_type_hint_schema, deferred_guard_schema);
        let widened = !is_empty_schema(&merged) && !is_empty_schema(&widening_schema);
        guarded_type_hints.settle_widening(widened);
        guard_domain.settle_widening(widened);
        let merged = if widened {
            union_schema_list(vec![merged, widening_schema])
        } else {
            merged
        };
        // Every Helm-falsy value either skips a self-guarded consumer,
        // survives every falsy-tolerant consumer, or takes a literal
        // fallback before any consumer runs. Keeping only the declared
        // falsy default made schema validity depend on which off-state
        // the chart happened to ship. Executed runtime requirements
        // independently restrict that escape. Falsy-tolerant uses (merge operands,
        // digest rows) extend the escape only for leaf paths: a falsy
        // parent would still abort its descendants' field reads, so
        // referenced descendants keep the strict base.
        let falsy_escape = if facts.contract.has_render_use
            && facts.contract.all_render_uses_self_guarded.holds()
            && !facts.contract.has_unconditional_render_use
        {
            Some(FalsyEscapeReason::SelfGuardedRenders)
        } else if facts.contract.has_render_use
            && facts.contract.all_render_uses_falsy_tolerant.holds()
            && !facts.contract.has_referenced_descendants
        {
            Some(FalsyEscapeReason::FalsyTolerantRenders)
        } else if fallback_hint_only_typing {
            Some(FalsyEscapeReason::FallbackHintOnly)
        } else {
            None
        };
        let merged = if !is_empty_schema(&merged)
            && let Some(reason) = falsy_escape
        {
            rules.push(PolicyRule::HelmFalsyEscape { reason });
            union_schema_list(vec![merged, helm_falsy_schema()])
        } else {
            merged
        };
        let preserve_explicit_null_default = preserve_explicit_null_default_by_contract
            || (facts.values_yaml.is_explicit_null
                && facts.contract.used_as_fragment
                && !is_empty_schema(&merged));

        // A declared object/array whose every render use sits under its own
        // truthy guard accepts explicit `null`: helm null-deletion removes
        // the key and the falsy guard skips the branch, so null never
        // reaches a consumer (datadog `datadog.securityContext`).
        let self_guarded_structure_tolerates_null = facts.contract.is_nullable
            && facts.contract.has_render_use
            && facts.contract.all_render_uses_self_guarded.holds()
            && is_object_or_array_schema(&merged);
        // A render-time merge inside the templates refills the path after
        // coalescing, and `mustMergeOverwrite` does not let a nil source
        // override the merged default. Explicit null is therefore safe when
        // no unconditional consumer observes the value before that merge.
        let runtime_default_tolerates_null = facts.values_yaml.has_runtime_default
            && !facts.contract.accepted_dependency_values_root_fragment
            && !facts.contract.has_unconditional_render_use;
        let nullable_scalar = is_scalar_like_schema(&merged) && facts.contract.is_nullable;
        let null_admission = if preserve_explicit_null_default {
            Some(NullAdmissionReason::ExplicitNullDefault)
        } else if nullable_scalar {
            Some(NullAdmissionReason::NullableScalar)
        } else if self_guarded_structure_tolerates_null {
            Some(NullAdmissionReason::SelfGuardedStructure)
        } else if runtime_default_tolerates_null {
            Some(NullAdmissionReason::RuntimeDefault)
        } else {
            None
        };
        let resolved = if let Some(reason) = null_admission
            && !is_empty_schema(&merged)
        {
            rules.push(PolicyRule::NullAdmitted { reason });
            add_null_schema(merged)
        } else if preserve_explicit_null_default {
            rules.push(PolicyRule::ExplicitNullUnconstrained);
            empty_schema()
        } else if facts.empty_map_placeholder_has_structural_object_use(&merged) {
            rules.push(PolicyRule::EmptyMapPlaceholder);
            merge_explicit_empty_placeholder(
                merged,
                facts.values_yaml.is_empty_map,
                // Bare `p.*` value rows also spell `*` (map-value flows),
                // so only STRUCTURED item rows prove a list shape here — and
                // a destructured `range $k, $v` iterates maps just as well,
                // so its member rows must keep the declared-`{}` map OPEN
                // for user-named entries instead of pinning the exact empty
                // off-state (cluster-autoscaler `extraEnvConfigMaps`).
                facts.contract.has_structured_item_descendants,
                facts.contract.has_render_use
                    && facts.contract.all_render_uses_self_guarded.holds(),
                facts.contract.used_as_fragment,
            )
        } else if facts.contract.used_as_serialized
            && facts.contract.has_referenced_descendants
            && is_empty_schema(&merged)
        {
            // Descendant rows insert under this unconstrained slot; the
            // carrier merge reads a bare `{}` as an empty placeholder and
            // closes it, while an explicit `additionalProperties: {}`
            // counts as openness evidence and survives.
            rules.push(PolicyRule::SerializedDescendantHost);
            serde_json::json!({ "additionalProperties": {} })
        } else {
            merged
        };
        PolicyOutcome {
            schema: resolved,
            evaluation: PolicyEvaluation {
                provider,
                declared_default,
                guard_domain,
                type_hints,
                guarded_type_hints,
                fallback_type_hints,
                merge_base,
                rules,
            },
        }
    }

    fn adjust_values_yaml_schema_for_value_path(
        values_yaml_schema: Value,
        facts: ValuePathSchemaFacts,
        provider_schema: &Value,
        disposition: &mut ChannelDisposition,
    ) -> Value {
        let values_yaml_schema =
            if facts.empty_map_placeholder_has_structural_object_use(provider_schema) {
                disposition.discard(DropReason::StructuralObjectPlaceholder);
                empty_schema()
            } else {
                values_yaml_schema
            };
        if facts.contract.accepted_values_root_fragment && facts.values_yaml.is_mapping {
            values_yaml_schema
        } else if facts.contract.used_as_fragment
            && is_empty_schema(provider_schema)
            && should_open_fragment_values_schema(&values_yaml_schema, facts)
        {
            disposition.adjust(ChannelAdjustment::OpenedFragment);
            open_fragment_values_schema(values_yaml_schema)
        } else {
            values_yaml_schema
        }
    }

    fn adjust_provider_schema_for_value_path(
        facts: ValuePathSchemaFacts,
        provider_schema: Value,
        values_yaml_schema: &Value,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
        disposition: &mut ChannelDisposition,
    ) -> Value {
        if facts.contract.used_as_fragment
            && is_scalar_schema(values_yaml_schema)
            && (is_scalar_like_schema(type_hint_schema)
                || is_scalar_like_schema(guard_predicate_schema))
            && let Some(restricted) =
                ForeignSchemaRestriction::Scalar.apply(provider_schema.clone())
        {
            disposition.adjust(ChannelAdjustment::RestrictedToScalar);
            restricted
        } else {
            provider_schema
        }
    }

    fn partial_scalar_schema_for_value_path(
        facts: ValuePathSchemaFacts,
        provider_schema: &Value,
        type_hint_schema: &Value,
        guard_predicate_schema: &Value,
    ) -> Value {
        if facts.contract.is_partial_scalar_value_path
            && !facts.contract.used_as_serialized
            && is_empty_schema(provider_schema)
            && is_empty_schema(type_hint_schema)
            && is_empty_schema(guard_predicate_schema)
            && facts.values_yaml.has_no_schema_evidence
        {
            scalar_union_schema()
        } else {
            empty_schema()
        }
    }

    fn resolve_merged_schema_for_value_path(
        input: MergedValuePathInputs,
        preserve_empty_string_fallback: bool,
    ) -> (Value, MergeBase) {
        let MergedValuePathInputs {
            facts,
            provider_schema,
            values_yaml_schema,
            guard_predicate_schema,
            type_hint_schema,
        } = input;
        let (base, merge_base) = if !is_empty_schema(&provider_schema) {
            if is_empty_schema(&values_yaml_schema) {
                (provider_schema, MergeBase::Provider)
            } else if facts.contract.has_referenced_descendants
                && is_declared_object_schema(&values_yaml_schema)
                && is_scalar_schema(&provider_schema)
            {
                // Some charts use scalar "preset" values that are fed into helpers which
                // expand into full K8s objects in the rendered manifest (e.g. affinity presets).
                // In these cases the *input* type in values.yaml is the scalar, not the output
                // object type, so prefer the values.yaml scalar schema.
                (
                    declared_shape_alone(facts.values_yaml.declared_types, values_yaml_schema),
                    MergeBase::DeclaredObjectOverScalarProvider,
                )
            } else if facts.contract.used_as_fragment
                && is_declared_object_schema(&values_yaml_schema)
                && is_open_string_map_schema(&provider_schema)
            {
                (
                    provider_schema,
                    MergeBase::ProviderStringMapOverDeclaredObject,
                )
            } else if facts.contract.used_as_fragment
                && is_scalar_schema(&values_yaml_schema)
                && is_object_or_array_schema(&provider_schema)
            {
                (
                    declared_shape_alone(facts.values_yaml.declared_types, values_yaml_schema),
                    MergeBase::DeclaredScalarOverStructuredProvider,
                )
            } else if let Some(values_yaml_ty) = schema_type(&values_yaml_schema)
                && is_scalar_schema(&values_yaml_schema)
                && schema_allows_type(&provider_schema, values_yaml_ty)
            {
                if preserve_empty_string_fallback
                    && values_yaml_ty == "string"
                    && !schema_permits_empty_string(&provider_schema)
                {
                    (
                        union_schema_list(vec![provider_schema, empty_string_schema()]),
                        MergeBase::ProviderWithEmptyStringFallback,
                    )
                } else {
                    (provider_schema, MergeBase::ProviderAdmitsDeclaredScalar)
                }
            } else {
                (
                    merge_two_schemas(provider_schema, values_yaml_schema),
                    MergeBase::ProviderMergedWithDeclared,
                )
            }
        } else if facts.contract.used_as_fragment
            && !facts.contract.used_as_serialized
            && (is_empty_schema(&values_yaml_schema) || facts.values_yaml.is_empty_map)
        {
            // A fragment-only path with no shape evidence (undeclared, or a
            // declared-`{}` placeholder) splices whatever the user supplies
            // and `toYaml` is total: scalars, sequences, and maps all
            // render in a mapping-value slot. The splice claims no
            // shape; independent consumers narrow through their own
            // guarded lanes.
            (empty_schema(), MergeBase::UnconstrainedFragment)
        } else if !is_empty_schema(&values_yaml_schema) {
            (
                declared_shape_alone(facts.values_yaml.declared_types, values_yaml_schema),
                MergeBase::DeclaredDefault,
            )
        } else {
            (empty_schema(), MergeBase::NoEvidence)
        };

        let base = merge_two_schemas(base, type_hint_schema);
        // Condition guards are MAY-BE dispatch evidence (`kindIs "map" x`
        // arms prove the chart handles maps), never a requirement: a
        // declared default shape must not erase a structurally handled
        // alternative, so the guard domain unions with the base instead of
        // intersecting it.
        let merged = if is_empty_schema(&base) || is_empty_schema(&guard_predicate_schema) {
            merge_two_schemas(base, guard_predicate_schema)
        } else {
            union_schema_list(vec![base, guard_predicate_schema])
        };
        (merged, merge_base)
    }
}

/// What the template does to the members of a map between the input and the sink.
struct SplicedMembers<'a> {
    /// Literal sibling keys in the splice's own mapping (metrics-server's `- name: tmp` beside
    /// `toYaml .Values.tmpVolume` at a Volume slot). A sibling may be conditional, so the sink
    /// holds these members or lacks them.
    supplied: &'a std::collections::BTreeSet<String>,
    /// Members a guard-scoped `omit` may remove before the sink reads the map (external-secrets'
    /// OpenShift-adapted `runAsUser`). Keys with lowerable retain guards come back as dedicated
    /// conditional arms.
    omitted: &'a std::collections::BTreeMap<String, Vec<ConditionalGuard>>,
}

impl SplicedMembers<'_> {
    fn changes(&self, key: &str) -> bool {
        self.supplied.contains(key) || self.omitted.contains_key(key)
    }

    /// The demand a sink's `schema` makes on the source: every source the sink can accept meets it.
    ///
    /// An omitted key stays an ACCEPTED, untyped member rather than an unknown one: the sink never
    /// sees it, so a closed payload must not reject the source for carrying it — and a key the
    /// provider does not know at all (sealed-secrets' `containerSecurityContext.enabled`) would
    /// otherwise force the whole object open through the declared-default rescue.
    fn necessary(&self, mut schema: Value) -> Value {
        if self.supplied.is_empty() && self.omitted.is_empty() {
            return schema;
        }
        let Some(object) = schema.as_object_mut() else {
            return schema;
        };
        if !self.omitted.is_empty() {
            self.forget_omitted(object);
        }
        if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|key| key.as_str().is_none_or(|key| !self.changes(key)));
            if required.is_empty() {
                object.remove("required");
            }
        }
        if let Some(refused) = object.get("not") {
            match self.sufficient(refused) {
                Value::Bool(false) => object.remove("not"),
                refused => object.insert("not".to_owned(), refused),
            };
        }
        for arms_key in ["allOf", "anyOf"] {
            if let Some(arms) = object.get_mut(arms_key).and_then(Value::as_array_mut) {
                for arm in arms {
                    *arm = self.necessary(arm.take());
                }
            }
        }
        self.keep_exclusive(object);
        schema
    }

    /// An omitted key takes any value, and a demand on the object as a whole (its size, the shape
    /// of its keys) does not carry over: only the retained members are the same on both sides.
    fn forget_omitted(&self, object: &mut serde_json::Map<String, Value>) {
        if object.contains_key("properties") || object.contains_key("additionalProperties") {
            let properties = object
                .entry("properties")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(properties) = properties.as_object_mut() {
                for key in self.omitted.keys() {
                    properties.insert(key.clone(), empty_schema());
                }
            }
        }
        for whole in [
            "minProperties",
            "maxProperties",
            "propertyNames",
            "dependencies",
            "if",
            "then",
            "else",
        ] {
            object.remove(whole);
        }
        if let Some(patterns) = object
            .get_mut("patternProperties")
            .and_then(Value::as_object_mut)
        {
            // An omitted key may match any pattern.
            for pattern in patterns.values_mut() {
                *pattern = empty_schema();
            }
        }
    }

    /// Exactly one arm holds at the sink: one of those that can hold, and no two that surely do.
    fn keep_exclusive(&self, object: &mut serde_json::Map<String, Value>) {
        let Some(arms) = object.get("oneOf").and_then(Value::as_array) else {
            return;
        };
        let possible: Vec<Value> = arms
            .iter()
            .cloned()
            .map(|arm| self.necessary(arm))
            .collect();
        let mut certain: Vec<Value> = arms.iter().map(|arm| self.sufficient(arm)).collect();
        if &possible == arms && &certain == arms {
            return;
        }
        object.remove("oneOf");
        certain.retain(|arm| arm != &Value::Bool(false));
        let mut demands = vec![serde_json::json!({ "anyOf": possible })];
        if certain.len() > 1 {
            let none = serde_json::json!({ "not": { "anyOf": certain } });
            certain.push(none);
            demands.push(serde_json::json!({ "oneOf": certain }));
        }
        if let Some(all) = object
            .entry("allOf")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
        {
            all.extend(demands);
        }
    }

    /// A demand on the source that no sink object built from it can fail: `false` where the
    /// members the template changes leave that open.
    fn sufficient(&self, schema: &Value) -> Value {
        let Some(object) = schema.as_object() else {
            return schema.clone();
        };
        let mut demand = serde_json::Map::new();
        for (keyword, operand) in object {
            let kept = match (keyword.as_str(), operand) {
                ("type" | "description", _) => Some(operand.clone()),
                ("required", Value::Array(keys)) => keys
                    .iter()
                    .all(|key| {
                        key.as_str()
                            .is_some_and(|key| !self.omitted.contains_key(key))
                    })
                    .then(|| operand.clone()),
                ("properties", Value::Object(members)) => members
                    .iter()
                    .all(|(key, member)| !self.supplied.contains(key) || is_empty_schema(member))
                    .then(|| operand.clone()),
                ("not", refused) => Some(self.necessary(refused.clone())),
                ("allOf" | "anyOf", Value::Array(arms)) => Some(Value::Array(
                    arms.iter().map(|arm| self.sufficient(arm)).collect(),
                )),
                _ => None,
            };
            let Some(kept) = kept else {
                return Value::Bool(false);
            };
            demand.insert(keyword.clone(), kept);
        }
        Value::Object(demand)
    }
}

mod go_format;
pub(crate) mod scalar_preimage;

use scalar_preimage::{
    helm_falsy_schema, plain_scalar_provider_preimage, split_segment_provider_preimage,
    stringified_plain_scalar_provider_preimage,
};
pub(crate) use scalar_preimage::{
    schema_covers_strict_plain_scalar_string, split_segment_rejection_pattern,
    strict_plain_scalar_string_schema,
};

/// Carries generation-owned state through conditional target lowering.
pub(crate) struct ConditionalTargetContext<'a> {
    pub(crate) values_yaml_doc: &'a YamlValue,
    pub(crate) acceptance_memo: &'a mut ConditionalSchemaAcceptanceMemo,
    pub(crate) declared_types: crate::DeclaredTypes,
    pub(crate) provider_resolutions: &'a crate::provider_resolution::ProviderSchemaResolutions,
}

pub(crate) fn conditional_target_schema(
    target_value_path: &ValuesPath,
    overlay: &ConditionalPathOverlay,
    context: &mut ConditionalTargetContext<'_>,
    branch_schema: Value,
    values_yaml_schema: &Value,
    resolved_fallback: Value,
    active_by_defaults: Option<bool>,
) -> Value {
    let schema = conditional_target_schema_inner(
        target_value_path,
        overlay,
        context,
        branch_schema,
        values_yaml_schema,
        resolved_fallback,
        active_by_defaults,
    );
    // A branch whose renders all sit behind the path's OWN truthy selection
    // (`if .Values.x`, `with`, `default`) never consumes a Helm-falsy value:
    // the guard skips or the fallback substitutes, so the branch's typing
    // holds only for truthy inputs. The self-guard predicates are
    // deliberately absent from the overlay key (they double as nullability
    // evidence), so the falsy escape must ride the arm schema itself. The
    // declared-default and values.yaml merges above may narrow the escape
    // away again, which is why it is restored after them.
    let facts = overlay.evidence.facts;
    if facts.has_render_use
        && facts.all_render_uses_self_guarded.holds()
        && !facts.has_unconditional_render_use
        && !crate::schema_model::is_empty_schema(&schema)
    {
        return union_schema_list(vec![schema, helm_falsy_schema()]);
    }
    schema
}

fn has_formatted_provider_restriction(
    overlay: &ConditionalPathOverlay,
    provider_resolutions: &crate::provider_resolution::ProviderSchemaResolutions,
) -> bool {
    overlay.evidence.provider_schema_uses.iter().any(|use_| {
        let formatted = matches!(
            use_.kind,
            ValueKind::GoFormattedMap | ValueKind::GoFormattedSequence
        ) || use_.kind == ValueKind::Scalar && use_.stringified;
        formatted
            && provider_resolutions
                .candidate_for_use(use_)
                .is_some_and(|candidate| {
                    !is_empty_schema(candidate.schema()) && candidate.schema() != &Value::Bool(true)
                })
    })
}

fn conditional_target_schema_inner(
    target_value_path: &ValuesPath,
    overlay: &ConditionalPathOverlay,
    context: &mut ConditionalTargetContext<'_>,
    branch_schema: Value,
    values_yaml_schema: &Value,
    resolved_fallback: Value,
    active_by_defaults: Option<bool>,
) -> Value {
    // Only a resolved provider restriction can override the intent/default rescue.
    if branch_schema == Value::Bool(false)
        || scalar_preimage::is_forbidden_serialized_preimage(&branch_schema)
        || has_formatted_provider_restriction(overlay, context.provider_resolutions)
    {
        return branch_schema;
    }
    let declared_default = yaml_value_at_values_path(context.values_yaml_doc, target_value_path)
        .and_then(|value| serde_json::to_value(value).ok());
    let self_guard_excludes_declared_default =
        self_guards_exclude_declared_default(target_value_path, overlay, context.values_yaml_doc);
    // A branch that rejects the path's own declared default narrows values
    // the chart itself ships.
    let mut rejects_declared_default = |schema: &Value| {
        declared_default
            .as_ref()
            .is_some_and(|default_value| !context.acceptance_memo.accepts(schema, default_value))
    };

    let branch_schema =
        preserve_positive_self_type_domains(target_value_path, overlay, branch_schema);

    // A serialized catch-all branch selected by the declared default still
    // needs that default's structural shape. A default outside the complement
    // belongs to another arm and must not overwrite this branch's provider
    // schema.
    let self_type_complement = overlay.guards.iter().any(|guard| {
        matches!(
            guard,
            ConditionalGuard::Not(inner)
                if matches!(
                    inner.as_ref(),
                    ConditionalGuard::TypeIs { path, .. }
                        if path == target_value_path
                )
        )
    });
    let branch_schema = if !self_guard_excludes_declared_default
        && active_by_defaults.is_some()
        && (!(overlay.evidence.facts.used_as_serialized
            || overlay.evidence.facts.used_as_yaml_serialized)
            || (self_type_complement && active_by_defaults == Some(true)))
        // A declared-`{}` placeholder claims no input shape for a fragment
        // branch: `toYaml` is total there, so the placeholder's
        // object typing must not narrow the branch.
        && !(overlay.evidence.facts.used_as_fragment
            && is_placeholder_fragment_object_schema(values_yaml_schema))
        && should_merge_values_yaml_into_conditional_branch(&branch_schema, values_yaml_schema)
    {
        // Into an untyped branch the declared shape would stand alone.
        let declared = if crate::schema_model::is_empty_schema(&branch_schema) {
            declared_shape_alone(context.declared_types, values_yaml_schema.clone())
        } else {
            values_yaml_schema.clone()
        };
        merge_schema_list(vec![branch_schema, declared])
    } else {
        branch_schema
    };
    let branch_schema =
        if !self_guard_excludes_declared_default && rejects_declared_default(&branch_schema) {
            declared_default.as_ref().map_or_else(
                || branch_schema.clone(),
                |default_value| {
                    default_compatible_branch_schema(
                        &branch_schema,
                        values_yaml_schema,
                        default_value,
                        overlay.evidence.facts.is_nullable,
                    )
                },
            )
        } else {
            branch_schema
        };
    // Guards inactive by defaults or undecidable on the values doc can still
    // be activated by a user who keeps the chart's other defaults.
    if active_by_defaults != Some(true) {
        if self_guard_excludes_declared_default {
            return branch_schema;
        }
        if is_placeholder_fragment_object_schema(&branch_schema)
            && !is_placeholder_fragment_object_schema(&resolved_fallback)
        {
            // The swap gives a vacuous placeholder branch the resolved
            // content, but never a shape that rejects the shipped default.
            return if rejects_declared_default(&resolved_fallback) {
                branch_schema
            } else {
                resolved_fallback
            };
        }
        // A branch whose renders all sit behind their own truthiness only
        // fires for truthy values, so it must keep accepting the shipped
        // (possibly falsy) default. A branch read unconditionally under its
        // guard may legitimately narrow the default away.
        if !overlay.evidence.facts.is_nullable {
            return branch_schema;
        }
    }

    // A row that depends on nothing but its own value holds for the shipped default like an
    // unconditional one; only a foreign condition can make the default another branch's concern.
    let depends_on_own_value = overlay
        .guards
        .iter()
        .all(|guard| tests_only_path(guard, target_value_path));
    if !depends_on_own_value && rejects_declared_default(&branch_schema) {
        declared_default
            .as_ref()
            .map_or(resolved_fallback.clone(), |default_value| {
                open_objects_rejecting_declared_members(resolved_fallback, default_value)
            })
    } else {
        branch_schema
    }
}

fn default_compatible_branch_schema(
    branch_schema: &Value,
    values_yaml_schema: &Value,
    default_value: &Value,
    nullable: bool,
) -> Value {
    // An explicitly DECLARED null default must stay accepted when every branch use tolerates null.
    // A branch that places the raw value keeps its strict typing.
    if default_value.is_null() && nullable {
        return union_schema_list(vec![branch_schema.clone(), type_schema("null")]);
    }
    let declared_type = if default_value.is_object() {
        Some("object")
    } else if default_value.is_array() {
        Some("array")
    } else {
        None
    };
    if declared_type.is_some_and(|schema_type| !schema_allows_type(branch_schema, schema_type)) {
        union_schema_list(vec![
            branch_schema.clone(),
            open_objects_rejecting_declared_members(values_yaml_schema.clone(), default_value),
        ])
    } else {
        open_objects_rejecting_declared_members(branch_schema.clone(), default_value)
    }
}

fn self_guards_exclude_declared_default(
    target_value_path: &ValuesPath,
    overlay: &ConditionalPathOverlay,
    values_yaml_doc: &YamlValue,
) -> bool {
    // A self-type partition that excludes the declared value never applies
    // to that value, even if foreign guards change. Its branch therefore
    // must not be widened back to the sample shape.
    let self_guards = overlay
        .guards
        .iter()
        .filter(|guard| tests_only_path(guard, target_value_path))
        .cloned()
        .collect::<Vec<_>>();
    !self_guards.is_empty()
        && evaluate_guard_set_on_values(&self_guards, values_yaml_doc) == Some(false)
}

fn tests_only_path(guard: &ConditionalGuard, path: &ValuesPath) -> bool {
    let tested = guard.value_paths();
    !tested.is_empty() && tested.iter().all(|tested| tested == path)
}

fn preserve_positive_self_type_domains(
    target_value_path: &ValuesPath,
    overlay: &ConditionalPathOverlay,
    mut branch_schema: Value,
) -> Value {
    // A branch with no assertion already admits every type in its guard.
    if is_empty_schema(&branch_schema) || branch_schema == Value::Bool(true) {
        return branch_schema;
    }
    // A branch keyed on the path's own positive type partition must stay
    // satisfiable for that type — the arm executes for it. A branch resolve
    // that contradicts its partition (an object guess for a `kindIs "slice"`
    // arm) merges with the partition instead.
    let mut positive_self_types = std::collections::BTreeSet::new();
    let mut visited = None;
    for guard in &overlay.guards {
        collect_positive_self_types(
            guard,
            target_value_path,
            false,
            &mut visited,
            &mut positive_self_types,
        );
    }
    for schema_type in positive_self_types {
        // A "number" partition over an integer-allowing branch is not a
        // contradiction: draft-07 `integer` is a value predicate that
        // integral floats satisfy, so the arm stays satisfiable while the
        // branch keeps rejecting fractional floats the render would place
        // into the provider slot (sealed-secrets' `typeOf`-dispatched
        // policy/v1 minAvailable).
        if schema_type == "number" && schema_allows_non_falsy_type(&branch_schema, "integer") {
            continue;
        }
        if !schema_allows_non_falsy_type(&branch_schema, &schema_type) {
            branch_schema = union_schema_list(vec![branch_schema, type_schema(&schema_type)]);
        }
    }
    branch_schema
}

fn collect_positive_self_types(
    guard: &helm_schema_core::ConditionalGuard,
    target_value_path: &ValuesPath,
    negated: bool,
    visited: &mut Option<ahash::AHashSet<(crate::condition_encoding::CompoundGuardId, bool)>>,
    out: &mut std::collections::BTreeSet<String>,
) {
    if let Some(id) = crate::condition_encoding::CompoundGuardId::of(guard)
        && !visited
            .get_or_insert_with(ahash::AHashSet::new)
            .insert((id, negated))
    {
        return;
    }
    match guard {
        helm_schema_core::ConditionalGuard::TypeIs { path, schema_type }
            if !negated && path == target_value_path =>
        {
            out.insert(schema_type.clone());
        }
        helm_schema_core::ConditionalGuard::Not(inner) => {
            collect_positive_self_types(inner, target_value_path, !negated, visited, out);
        }
        helm_schema_core::ConditionalGuard::AllOf(guards)
        | helm_schema_core::ConditionalGuard::AnyOf(guards) => {
            for guard in guards.iter() {
                collect_positive_self_types(guard, target_value_path, negated, visited, out);
            }
        }
        helm_schema_core::ConditionalGuard::Validity(_)
        | helm_schema_core::ConditionalGuard::Decision(_)
        | helm_schema_core::ConditionalGuard::Requirement(_)
        | helm_schema_core::ConditionalGuard::Truthy { .. }
        | helm_schema_core::ConditionalGuard::With { .. }
        | helm_schema_core::ConditionalGuard::IntGt { .. }
        | helm_schema_core::ConditionalGuard::IntLt { .. }
        | helm_schema_core::ConditionalGuard::HasKey { .. }
        | helm_schema_core::ConditionalGuard::ContainsMemberEquals { .. }
        | helm_schema_core::ConditionalGuard::ContainsTruthyMember { .. }
        | helm_schema_core::ConditionalGuard::ContainsEquals { .. }
        | helm_schema_core::ConditionalGuard::Eq { .. }
        | helm_schema_core::ConditionalGuard::NotEq { .. }
        | helm_schema_core::ConditionalGuard::Absent { .. }
        | helm_schema_core::ConditionalGuard::TypeIs { .. }
        | helm_schema_core::ConditionalGuard::MatchesPattern { .. }
        | helm_schema_core::ConditionalGuard::MatchesValue {
            path: _,
            pattern: _,
        }
        | helm_schema_core::ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | helm_schema_core::ConditionalGuard::AtMostOneMember { .. }
        | helm_schema_core::ConditionalGuard::MinMembers { .. } => {}
    }
}

fn schema_allows_non_falsy_type(schema: &Value, schema_type: &str) -> bool {
    if SchemaNode::from_value(schema.clone()).is_not_reference(
        &helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(HELM_TRUTHY_DEFINITION_NAME),
    ) {
        return false;
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(arms) = schema.get(keyword).and_then(Value::as_array) {
            return arms
                .iter()
                .any(|arm| schema_allows_non_falsy_type(arm, schema_type));
        }
    }
    schema_allows_type(schema, schema_type)
}

mod declared_default;

pub(crate) use declared_default::{
    ConditionalSchemaAcceptanceMemo, open_objects_rejecting_declared_members,
    preserve_declared_default_with_definitions,
};
use declared_default::{
    schema_type_for_guard_value, should_merge_values_yaml_into_conditional_branch,
    should_open_fragment_values_schema,
};
