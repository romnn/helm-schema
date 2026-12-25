use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::generation_decisions::{BaseOwnerDecision, BaseOwnerRule, QualifiedContract};
use crate::overlay_lowering::{ConditionalBaseEffect, LoweredConjunct};
use crate::path_resolver::ResolvedPathSchema;
use crate::schema_model::is_fixed_object_schema;
use crate::schema_node::SchemaNode;

/// The owner of a path's unconditional base schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseOwner {
    /// Not a conditional target: the resolved schema verbatim.
    Resolved,
    /// A serialization transform owns the subtree because its sink exposes
    /// provenance without exposing input shape.
    Serialized,
    /// Preserved conditional target: the resolved schema with fixed objects
    /// unclosed.
    ResolvedUnclosed,
    /// Guarded-only target: an unconstrained schema.
    Empty,
    /// Pathless dependency root with guarded-only descendants: an open,
    /// untyped carrier. Helm's table assertion on the root is its own
    /// requirement, which below a pruned ancestor admits a surviving null.
    UnknownObject,
    /// The path's independent contract conjoined beneath a
    /// serialization-owned ancestor.
    IndependentContract,
    /// A strict ancestor owns this subtree through replacement.
    OwnedByAncestor,
}

impl BaseOwner {
    pub(crate) fn schema(self, resolved_path: &ResolvedPathSchema) -> Option<SchemaNode> {
        match self {
            Self::Resolved | Self::Serialized => {
                Some(SchemaNode::foreign(resolved_path.schema.clone()))
            }
            Self::ResolvedUnclosed => Some(SchemaNode::foreign(unclose_fixed_objects(
                resolved_path.schema.clone(),
            ))),
            Self::Empty => Some(SchemaNode::foreign(crate::schema_model::empty_schema())),
            Self::UnknownObject => Some(SchemaNode::untyped_member_host()),
            Self::IndependentContract => resolved_path
                .independent_base_contract
                .as_ref()
                .map(crate::path_resolver::IndependentBaseContract::schema),
            Self::OwnedByAncestor => None,
        }
    }

    pub(crate) const fn replaces(self) -> bool {
        match self {
            Self::Serialized | Self::ResolvedUnclosed | Self::Empty => true,
            Self::Resolved
            | Self::UnknownObject
            | Self::OwnedByAncestor
            | Self::IndependentContract => false,
        }
    }

    pub(crate) const fn owns_descendants(self) -> bool {
        match self {
            Self::Serialized => true,
            Self::Resolved
            | Self::ResolvedUnclosed
            | Self::Empty
            | Self::UnknownObject
            | Self::OwnedByAncestor
            | Self::IndependentContract => false,
        }
    }

    pub(crate) const fn preserves_descendants(self) -> bool {
        match self {
            Self::ResolvedUnclosed => true,
            Self::Resolved
            | Self::Serialized
            | Self::Empty
            | Self::UnknownObject
            | Self::OwnedByAncestor
            | Self::IndependentContract => false,
        }
    }
}

pub(crate) fn classify_base(
    resolved_path: &ResolvedPathSchema,
    conditional_targets: &ConditionalTargetIndex,
    owning_ancestors: &BTreeSet<Vec<String>>,
    preserving_ancestors: &BTreeSet<Vec<String>>,
) -> BaseOwnerDecision {
    let (owner, rule) = select_base_owner(
        resolved_path,
        conditional_targets,
        owning_ancestors,
        preserving_ancestors,
    );
    let qualified_contract = match (&resolved_path.independent_base_contract, owner) {
        (None, _) => QualifiedContract::NotQualified,
        (Some(_), BaseOwner::IndependentContract) => QualifiedContract::Retained,
        (Some(_), _) => QualifiedContract::Discarded,
    };
    BaseOwnerDecision {
        owner,
        rule,
        qualified_contract,
    }
}

fn select_base_owner(
    resolved_path: &ResolvedPathSchema,
    conditional_targets: &ConditionalTargetIndex,
    owning_ancestors: &BTreeSet<Vec<String>>,
    preserving_ancestors: &BTreeSet<Vec<String>>,
) -> (BaseOwner, BaseOwnerRule) {
    let has_owning_ancestor = (1..resolved_path.path_segments.len()).any(|length| {
        resolved_path
            .path_segments
            .get(..length)
            .is_some_and(|path| owning_ancestors.contains(path))
    });
    if conditional_targets.has_guarded_only_item_ancestor(&resolved_path.path_segments) {
        // Wildcard descendants of a guarded collection belong to that
        // collection's conditional lane. Inserting them into the base would
        // rebuild an unconditional object carrier and eliminate valid array
        // lanes. Literal descendants remain independent base evidence.
        return (
            BaseOwner::OwnedByAncestor,
            BaseOwnerRule::GuardedCollectionMember,
        );
    }
    if has_owning_ancestor {
        let owner = if resolved_path.independent_base_contract.is_some() {
            BaseOwner::IndependentContract
        } else {
            BaseOwner::OwnedByAncestor
        };
        return (owner, BaseOwnerRule::OwningAncestor);
    }

    let has_preserving_ancestor = (1..resolved_path.path_segments.len()).any(|length| {
        resolved_path
            .path_segments
            .get(..length)
            .is_some_and(|path| preserving_ancestors.contains(path))
    });

    if is_pathless_dependency_root_with_guarded_descendant(resolved_path, conditional_targets) {
        return (
            BaseOwner::UnknownObject,
            BaseOwnerRule::PathlessDependencyRoot,
        );
    }

    let target = conditional_targets.targets.get(&resolved_path.value_path);
    if has_preserving_ancestor {
        if let Some(target) = target {
            return (target.owner(), BaseOwnerRule::PreservingAncestorTarget);
        }
    } else if resolved_path.used_as_serialized {
        return (BaseOwner::Serialized, BaseOwnerRule::SerializedRender);
    }

    if let Some(target) = target {
        return (target.owner(), BaseOwnerRule::ConditionalTarget);
    }

    if resolved_path.used_as_serialized {
        return (BaseOwner::Serialized, BaseOwnerRule::SerializedRender);
    }

    (BaseOwner::Resolved, BaseOwnerRule::Unconditional)
}

/// Unclose fixed objects (top level or union arms) in a conditional target's
/// base: overlays own keys the resolved shape does not know about, so a
/// closed base would reject values the guarded renders accept.
fn unclose_fixed_objects(schema: Value) -> Value {
    unclose_fixed_objects_in_union(schema, false)
}

fn unclose_fixed_objects_in_union(mut schema: Value, in_union: bool) -> Value {
    let fixed_object = is_fixed_object_schema(&schema);
    // The declared-`{}` off-state placeholder only uncloses when it IS the
    // base: inside a union its siblings already carry every lane the
    // guarded renders reach, and opening it to any object would erase them
    // (trivy's provider-typed `nodeSelector` sits beside the placeholder).
    let exact_empty_object = !in_union
        && schema.get("maxProperties").and_then(Value::as_u64) == Some(0)
        && schema.get("type").and_then(Value::as_str) == Some("object");
    if (fixed_object || exact_empty_object)
        && let Some(object) = schema.as_object_mut()
    {
        if exact_empty_object {
            object.remove("maxProperties");
        }
        object.insert("additionalProperties".to_string(), serde_json::json!({}));
        return schema;
    }
    if let Some(object) = schema.as_object_mut() {
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(arms)) = object.get_mut(key) {
                for arm in arms {
                    *arm = unclose_fixed_objects_in_union(std::mem::take(arm), true);
                }
            }
        }
    }
    schema
}

fn is_pathless_dependency_root_with_guarded_descendant(
    resolved_path: &ResolvedPathSchema,
    conditional_targets: &ConditionalTargetIndex,
) -> bool {
    resolved_path.accepted_dependency_values_root_fragment
        && resolved_path.used_as_pathless_fragment
        && conditional_targets.has_guarded_only_descendant(&resolved_path.path_segments)
}

#[derive(Debug, Clone, Copy)]
struct ConditionalTargetSummary {
    preserve_base_schema: bool,
}

impl ConditionalTargetSummary {
    fn owner(self) -> BaseOwner {
        if self.preserve_base_schema {
            BaseOwner::ResolvedUnclosed
        } else {
            BaseOwner::Empty
        }
    }
}

#[derive(Clone)]
pub(crate) struct ConditionalTargetIndex {
    targets: BTreeMap<helm_schema_core::ValuesPath, ConditionalTargetSummary>,
    /// Targets whose base is wholly owned by guarded overlays. Declared
    /// defaults must not rebuild these paths or anything beneath them.
    pub(crate) guarded_only_paths: BTreeSet<Vec<String>>,
}

impl ConditionalTargetIndex {
    pub(crate) fn from_conditionals(conditionals: &[LoweredConjunct]) -> Self {
        let mut targets = BTreeMap::new();
        let mut required_bases = BTreeSet::new();
        // The values root's base is the authoring policy, which no overlay owns.
        for conditional in conditionals.iter().filter(|conditional| {
            conditional
                .carrier
                .target_value_path
                .segments()
                .next()
                .is_some()
        }) {
            let preserve_base_schema = match conditional.carrier.base_effect {
                ConditionalBaseEffect::None => continue,
                ConditionalBaseEffect::Own => false,
                ConditionalBaseEffect::Preserve => true,
                ConditionalBaseEffect::Require => {
                    required_bases.insert(conditional.carrier.target_value_path.clone());
                    continue;
                }
            };
            let entry = targets
                .entry(conditional.carrier.target_value_path.clone())
                .or_insert(ConditionalTargetSummary {
                    preserve_base_schema: false,
                });
            entry.preserve_base_schema |= preserve_base_schema;
        }
        for path in required_bases {
            if let Some(target) = targets.get_mut(&path) {
                target.preserve_base_schema = true;
            }
        }
        let guarded_only_paths = targets
            .iter()
            .filter(|(_, target)| !target.preserve_base_schema)
            .map(|(path, _)| {
                path.segments()
                    .map(helm_schema_core::Segment::encode_component)
                    .collect()
            })
            .collect();
        Self {
            targets,
            guarded_only_paths,
        }
    }

    fn has_guarded_only_descendant(&self, path_segments: &[String]) -> bool {
        self.guarded_only_paths.iter().any(|target_path| {
            target_path.len() > path_segments.len() && target_path.starts_with(path_segments)
        })
    }

    fn has_guarded_only_item_ancestor(&self, path_segments: &[String]) -> bool {
        self.guarded_only_paths.iter().any(|target_path| {
            path_segments.len() > target_path.len()
                && path_segments.starts_with(target_path)
                && path_segments
                    .get(target_path.len())
                    .is_some_and(|segment| segment == "*")
        })
    }
}
