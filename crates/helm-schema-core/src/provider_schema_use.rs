use crate::{
    MergeProjection, PlainScalarPlacement, ResourceRef, SplitSegmentUse, ValueKind, ValuesPath,
    YamlPath,
};

/// Which source values reach one render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceReach {
    /// Only Helm-truthy values: a guard skips every other one, or a default replaces it.
    Truthy,
    /// Every value but null.
    NonNull,
    /// Every value.
    Any,
}

/// Contract fact that needs a Kubernetes resource schema lookup.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderSchemaUse {
    /// Canonical values path whose runtime value reaches the provider slot.
    pub value_path: ValuesPath,
    /// Structural path of the slot in the rendered Kubernetes resource.
    pub path: YamlPath,
    /// How the value contributes to rendered YAML at the slot.
    pub kind: ValueKind,
    /// Whether Go template rendering stringifies the source before the
    /// completed YAML document reparses it.
    pub stringified: bool,
    /// The executed file removes Helm's nil marker before decoding this serialization.
    pub strip_marker: bool,
    /// Positive placement certificate scoped to this provider occurrence.
    pub plain_scalar_placement: PlainScalarPlacement,
    /// Executed text relation from this input to the complete scalar spelling.
    pub text_preimage: Option<crate::TextPreimage>,
    /// Resource whose schema owns the slot.
    pub resource: ResourceRef,
    /// Whether the value is the collection directly ranged by the template.
    pub is_self_range_collection: bool,
    /// The part of the source's domain that this render reads.
    ///
    /// This stays per-use because another render of the same values path may
    /// read more of it: the slot's demand holds only for what reaches it.
    pub source_reach: SourceReach,
    /// Literal member keys the template writes beside the splice in the
    /// same mapping; the slot schema's `required` must not re-demand them.
    pub template_supplied_member_keys: std::collections::BTreeSet<String>,
    /// Set when the rendered text is one separator-delimited segment of the
    /// source string; the slot schema constrains that segment only.
    pub split_segment: Option<SplitSegmentUse>,
    /// Set when the value renders as one layer of an ordered `merge`: a
    /// shadowed layer's members reach the slot only where every earlier
    /// layer lacks them.
    pub merge_layers: Option<MergeProjection>,
    /// Set when the rendered text is the collection's RANGE KEY rather than
    /// its value: a string-only slot then excludes the integer keys of a
    /// non-empty list lane.
    pub range_key: bool,
    /// A nil source emits empty text across this whole plain block value.
    ///
    /// The provider receives YAML null, which can require source presence
    /// without constraining the types Sprig quotes.
    pub nil_omitting: bool,
    /// Literal member keys a guard-scoped `omit` may remove from the
    /// rendered map before the sink reads it: the slot's whole-payload
    /// typing must exclude them, and each key's member typing is re-added
    /// only under its RETAIN guards (empty means never).
    pub omitted_members: std::collections::BTreeMap<String, Vec<crate::ConditionalGuard>>,
    /// Decoded conditions gating the render this use rides. Synthesized
    /// merge-layer arms must carry them: without the gates a dormant state
    /// (KPS's `defaultRules.create: false`) would still be typed by the
    /// layer arms even though nothing renders.
    pub outer_guards: Vec<crate::ConditionalGuard>,
}
