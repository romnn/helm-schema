//! Lint constraints compiled part by part, each distinct part once per
//! generation.
//!
//! A constraint `if condition then then_value` is judged against the
//! document `{definitions: D, allOf: [{if: condition, then: then_value}]}`,
//! where `D` holds the provider and condition definitions the constraint
//! reaches and any built-ins those schemas reference. Its verdict is a
//! structural draft-07 expression over leaf parts: `if`/`then`/`else`
//! evaluates its branch condition directly; `allOf`, `anyOf`, and `not`
//! evaluate their members directly; object wrappers limited to `type`,
//! `required`, `properties`, `additionalProperties`, and `propertyNames` judge
//! objectness, required keys, property names, and each child
//! property/additional-property subschema directly; collection wrappers limited
//! to `type`, `items`, and `additionalProperties`, tuple wrappers limited to
//! `type`, `minItems`, `maxItems`, `items`, and `additionalItems`, and array
//! `contains` wrappers limited to `type` and `contains` judge their child
//! subschemas directly; a sole `$ref`
//! (draft-07 ignores its siblings anyway) is its target in `D` when that
//! body is a valid draft-07 schema (unshadowed built-in targets compile
//! directly as shared parts), since meta-validation never looks inside
//! `definitions`.
//! Every other schema is a part, compiled as `{definitions: D', allOf: [part]}`
//! with `D'` the definitions of `D` it reaches. A part therefore depends
//! only on its text and on the names and sources of those definitions,
//! whose bodies never change once named, and is shared by every constraint
//! and every property path that reaches it alike.
//!
//! The constraint fails to compile exactly when one of its parts does:
//! draft-07 meta-validation checks each subschema independently and never
//! looks inside `definitions`, every reference a part resolves resolves to
//! the same body, and every definition of `D` is reached from some part. A
//! constraint whose text or definitions hold another reference or an
//! identifier resolves it against the whole document, so it is compiled
//! whole.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use serde_json::Value;

/// Fast non-cryptographic hasher for `(usize, u64)` verdict cache keys.
#[derive(Default)]
struct FastPairHasher(u64);

impl Hasher for FastPairHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^ (h >> 27)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0.rotate_left(5) ^ u64::try_from(value).unwrap_or(u64::MAX))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type FastPairMap<K, V> = HashMap<K, V, BuildHasherDefault<FastPairHasher>>;

use crate::condition_encoding::{
    EncodedPrefix, HELM_TRUTHY_DEFINITION_NAME, SufficientCondition, helm_truthy_definition_schema,
    value_references_helm_truthy,
};
use crate::resolve_policy::scalar_preimage::{
    references_serialized_schema, serialized_definition_bodies,
};

/// The map a reachable definition's body is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DefinitionSource {
    Provider,
    Condition,
    Builtin,
}

struct SourceMaps<T> {
    provider: AHashMap<String, T>,
    condition: AHashMap<String, T>,
    builtin: AHashMap<String, T>,
}

impl<T> Default for SourceMaps<T> {
    fn default() -> Self {
        Self {
            provider: AHashMap::new(),
            condition: AHashMap::new(),
            builtin: AHashMap::new(),
        }
    }
}

impl<T> SourceMaps<T> {
    fn map(&self, source: DefinitionSource) -> &AHashMap<String, T> {
        match source {
            DefinitionSource::Provider => &self.provider,
            DefinitionSource::Condition => &self.condition,
            DefinitionSource::Builtin => &self.builtin,
        }
    }

    fn map_mut(&mut self, source: DefinitionSource) -> &mut AHashMap<String, T> {
        match source {
            DefinitionSource::Provider => &mut self.provider,
            DefinitionSource::Condition => &mut self.condition,
            DefinitionSource::Builtin => &mut self.builtin,
        }
    }

    fn len(&self) -> usize {
        self.provider.len() + self.condition.len() + self.builtin.len()
    }
}

/// The definitions of one constraint's document by name.
type Scope = BTreeMap<String, DefinitionSource>;

#[derive(Clone, Copy)]
enum ScopeView<'a> {
    Local(&'a Scope),
    WithPrefix {
        prefix: &'a Scope,
        residual: &'a Scope,
    },
}

impl<'a> ScopeView<'a> {
    fn get_key_value(self, name: &str) -> Option<(&'a String, &'a DefinitionSource)> {
        match self {
            Self::Local(scope) => scope.get_key_value(name),
            Self::WithPrefix { prefix, residual } => prefix
                .get_key_value(name)
                .or_else(|| residual.get_key_value(name)),
        }
    }

    fn get(self, name: &str) -> Option<DefinitionSource> {
        self.get_key_value(name).map(|(_, source)| *source)
    }
}

/// Everything a part's verdict and compilation depend on: its text and
/// each definition of the constraint's document it reaches.
#[derive(PartialEq, Eq, Hash)]
struct PartKey {
    schema: String,
    definitions: Vec<(String, DefinitionSource)>,
}

/// `if condition then then_value`, as the boolean structure of its parts,
/// or as one part when it addresses its own document.
pub(crate) struct ConstraintValidator(ConstraintJudge);

enum ConstraintJudge {
    Split {
        condition: Rc<Judge>,
        then: Rc<Judge>,
    },
    Whole(Rc<Judge>),
}

impl ConstraintValidator {
    #[cfg(test)]
    pub(crate) fn is_valid(&self, instance: &Value) -> bool {
        let addr = std::ptr::from_ref(instance).addr();
        let mut verdicts = FastPairMap::default();
        self.evaluate(instance, |judge, instance| {
            judge.is_valid_cached(instance, addr, &mut verdicts)
        })
    }

    fn evaluate(&self, instance: &Value, mut check: impl FnMut(&Judge, &Value) -> bool) -> bool {
        match &self.0 {
            ConstraintJudge::Split { condition, then } => {
                !check(condition, instance) || check(then, instance)
            }
            ConstraintJudge::Whole(constraint) => check(constraint, instance),
        }
    }
}

/// A schema's verdict over its compiled parts, identified uniquely within one [`LintValidators`].
struct Judge {
    id: u64,
    kind: JudgeKind,
}

const TYPE_NULL: u8 = 1 << 0;
const TYPE_BOOLEAN: u8 = 1 << 1;
const TYPE_INTEGER: u8 = 1 << 2;
const TYPE_NUMBER: u8 = 1 << 3;
const TYPE_STRING: u8 = 1 << 4;
const TYPE_ARRAY: u8 = 1 << 5;
const TYPE_OBJECT: u8 = 1 << 6;

#[inline]
fn single_type_bit(name: &str) -> Option<u8> {
    match name {
        "null" => Some(TYPE_NULL),
        "boolean" => Some(TYPE_BOOLEAN),
        "integer" => Some(TYPE_INTEGER),
        "number" => Some(TYPE_NUMBER),
        "string" => Some(TYPE_STRING),
        "array" => Some(TYPE_ARRAY),
        "object" => Some(TYPE_OBJECT),
        _ => None,
    }
}

fn parse_type_mask(value: &Value) -> Option<u8> {
    match value {
        Value::String(name) => single_type_bit(name),
        Value::Array(items) if !items.is_empty() => {
            let mut mask = 0u8;
            for item in items {
                let bit = single_type_bit(item.as_str()?)?;
                if mask & bit != 0 {
                    return None;
                }
                mask |= bit;
            }
            Some(mask)
        }
        _ => None,
    }
}

#[inline]
fn matches_type_mask(mask: u8, instance: &Value) -> bool {
    match instance {
        Value::Null => mask & TYPE_NULL != 0,
        Value::Bool(_) => mask & TYPE_BOOLEAN != 0,
        Value::String(_) => mask & TYPE_STRING != 0,
        Value::Array(_) => mask & TYPE_ARRAY != 0,
        Value::Object(_) => mask & TYPE_OBJECT != 0,
        Value::Number(number) => {
            if mask & TYPE_NUMBER != 0 {
                true
            } else if mask & TYPE_INTEGER != 0 {
                number.is_i64()
                    || number.is_u64()
                    || number
                        .as_f64()
                        .is_some_and(|float| float.is_finite() && float.fract() == 0.0)
            } else {
                false
            }
        }
    }
}

enum JudgeKind {
    Bool(bool),
    TypeMask(u8),
    ConstNull,
    ConstBool(bool),
    ConstString(String),
    Part(jsonschema::Validator),
    AllOf(Vec<Rc<Judge>>),
    AnyOf(Vec<Rc<Judge>>),
    Not(Rc<Judge>),
    IfThenElse {
        condition: Rc<Judge>,
        then: Option<Rc<Judge>>,
        else_: Option<Rc<Judge>>,
    },
    ObjectProperties {
        require_object: bool,
        required: Vec<String>,
        properties: Vec<(String, Rc<Judge>)>,
        additional_properties: Option<Rc<Judge>>,
        property_names: Option<Rc<Judge>>,
    },
    CollectionItems {
        require_array: bool,
        items: Rc<Judge>,
        additional_properties: Option<Rc<Judge>>,
    },
    TupleItems {
        require_array: bool,
        min_items: Option<usize>,
        max_items: Option<usize>,
        items: Vec<Rc<Judge>>,
        additional_items: Option<Rc<Judge>>,
    },
    ContainsItems {
        require_array: bool,
        contains: Rc<Judge>,
    },
}

impl Judge {
    fn is_valid_cached(
        &self,
        instance: &Value,
        instance_addr: usize,
        verdicts: &mut FastPairMap<(usize, u64), bool>,
    ) -> bool {
        if let Some(valid) = self.is_valid_leaf(instance) {
            return valid;
        }
        let key = (instance_addr, self.id);
        if let Some(&valid) = verdicts.get(&key) {
            return valid;
        }
        let valid = self.eval_uncached(instance, instance_addr, verdicts);
        verdicts.insert(key, valid);
        valid
    }

    #[inline]
    fn is_valid_leaf(&self, instance: &Value) -> Option<bool> {
        match &self.kind {
            JudgeKind::Bool(value) => Some(*value),
            JudgeKind::TypeMask(mask) => Some(matches_type_mask(*mask, instance)),
            JudgeKind::ConstNull => Some(instance.is_null()),
            JudgeKind::ConstBool(expected) => Some(instance.as_bool() == Some(*expected)),
            JudgeKind::ConstString(expected) => Some(instance.as_str() == Some(expected.as_str())),
            _ => None,
        }
    }

    fn eval_uncached(
        &self,
        instance: &Value,
        instance_addr: usize,
        verdicts: &mut FastPairMap<(usize, u64), bool>,
    ) -> bool {
        match &self.kind {
            JudgeKind::Bool(value) => *value,
            JudgeKind::TypeMask(mask) => matches_type_mask(*mask, instance),
            JudgeKind::ConstNull => instance.is_null(),
            JudgeKind::ConstBool(expected) => instance.as_bool() == Some(*expected),
            JudgeKind::ConstString(expected) => instance.as_str() == Some(expected.as_str()),
            JudgeKind::Part(validator) => validator.is_valid(instance),
            JudgeKind::AllOf(members) => members
                .iter()
                .all(|member| member.is_valid_cached(instance, instance_addr, verdicts)),
            JudgeKind::AnyOf(members) => members
                .iter()
                .any(|member| member.is_valid_cached(instance, instance_addr, verdicts)),
            JudgeKind::Not(inner) => !inner.is_valid_cached(instance, instance_addr, verdicts),
            JudgeKind::IfThenElse {
                condition,
                then,
                else_,
            } => {
                if condition.is_valid_cached(instance, instance_addr, verdicts) {
                    then.as_ref().is_none_or(|branch| {
                        branch.is_valid_cached(instance, instance_addr, verdicts)
                    })
                } else {
                    else_.as_ref().is_none_or(|branch| {
                        branch.is_valid_cached(instance, instance_addr, verdicts)
                    })
                }
            }
            JudgeKind::ObjectProperties {
                require_object,
                required,
                properties,
                additional_properties,
                property_names,
            } => Self::is_valid_object_properties(
                instance,
                *require_object,
                required,
                properties,
                additional_properties.as_deref(),
                property_names.as_deref(),
                verdicts,
            ),
            JudgeKind::CollectionItems {
                require_array,
                items,
                additional_properties,
            } => match instance {
                Value::Array(elements) => elements.iter().all(|element| {
                    items.is_valid_cached(element, std::ptr::from_ref(element).addr(), verdicts)
                }),
                Value::Object(map) if !*require_array => {
                    additional_properties.as_ref().is_none_or(|extra| {
                        map.values().all(|value| {
                            extra.is_valid_cached(value, std::ptr::from_ref(value).addr(), verdicts)
                        })
                    })
                }
                _ => !*require_array,
            },
            JudgeKind::TupleItems {
                require_array,
                min_items,
                max_items,
                items,
                additional_items,
            } => Self::is_valid_tuple_items(
                instance,
                *require_array,
                *min_items,
                *max_items,
                items,
                additional_items.as_deref(),
                verdicts,
            ),
            JudgeKind::ContainsItems {
                require_array,
                contains,
            } => match instance {
                Value::Array(elements) => elements.iter().any(|element| {
                    contains.is_valid_cached(element, std::ptr::from_ref(element).addr(), verdicts)
                }),
                _ => !*require_array,
            },
        }
    }

    fn is_valid_object_properties(
        instance: &Value,
        require_object: bool,
        required: &[String],
        properties: &[(String, Rc<Self>)],
        additional_properties: Option<&Self>,
        property_names: Option<&Self>,
        verdicts: &mut FastPairMap<(usize, u64), bool>,
    ) -> bool {
        let Value::Object(map) = instance else {
            return !require_object;
        };
        if !required.iter().all(|name| map.contains_key(name)) {
            return false;
        }
        if let Some(extra) = additional_properties {
            let valid = map.iter().all(|(name, value)| {
                let target = properties
                    .binary_search_by(|(known, _)| known.as_str().cmp(name.as_str()))
                    .ok()
                    .and_then(|index| properties.get(index))
                    .map_or(extra, |(_, child)| child.as_ref());
                target.is_valid_cached(value, std::ptr::from_ref(value).addr(), verdicts)
            });
            if !valid {
                return false;
            }
        } else if map.len() < properties.len() {
            let valid = map.iter().all(|(name, value)| {
                properties
                    .binary_search_by(|(known, _)| known.as_str().cmp(name.as_str()))
                    .ok()
                    .and_then(|index| properties.get(index))
                    .is_none_or(|(_, child)| {
                        child.is_valid_cached(value, std::ptr::from_ref(value).addr(), verdicts)
                    })
            });
            if !valid {
                return false;
            }
        } else if !properties.iter().all(|(name, child)| {
            map.get(name).is_none_or(|value| {
                child.is_valid_cached(value, std::ptr::from_ref(value).addr(), verdicts)
            })
        }) {
            return false;
        }
        property_names.is_none_or(|names| {
            // Ephemeral key values live on the stack and reuse the same address
            // across iterations, so each key uses a cleared local verdict map.
            let mut key_verdicts = FastPairMap::default();
            map.keys().all(|name| {
                key_verdicts.clear();
                let key_value = Value::String(name.clone());
                names.is_valid_cached(
                    &key_value,
                    std::ptr::from_ref(&key_value).addr(),
                    &mut key_verdicts,
                )
            })
        })
    }

    fn is_valid_tuple_items(
        instance: &Value,
        require_array: bool,
        min_items: Option<usize>,
        max_items: Option<usize>,
        items: &[Rc<Self>],
        additional_items: Option<&Self>,
        verdicts: &mut FastPairMap<(usize, u64), bool>,
    ) -> bool {
        let Value::Array(elements) = instance else {
            return !require_array;
        };
        min_items.is_none_or(|min| elements.len() >= min)
            && max_items.is_none_or(|max| elements.len() <= max)
            && elements.iter().zip(items.iter()).all(|(element, item)| {
                item.is_valid_cached(element, std::ptr::from_ref(element).addr(), verdicts)
            })
            && additional_items.is_none_or(|extra| {
                elements
                    .get(items.len()..)
                    .into_iter()
                    .flatten()
                    .all(|element| {
                        extra.is_valid_cached(element, std::ptr::from_ref(element).addr(), verdicts)
                    })
            })
    }
}

/// A draft-07 structural combinator whose children can be judged independently.
enum StructuralSchema<'v> {
    Bool(bool),
    TypeMask(u8),
    ConstNull,
    ConstBool(bool),
    ConstString(&'v str),
    Junction(Junction, &'v [Value]),
    Not(&'v Value),
    IfThenElse {
        condition: &'v Value,
        then: Option<&'v Value>,
        else_: Option<&'v Value>,
    },
    ObjectProperties {
        require_object: bool,
        required: Vec<String>,
        properties: Vec<(&'v str, &'v Value)>,
        additional_properties: Option<&'v Value>,
        property_names: Option<&'v Value>,
    },
    CollectionItems {
        require_array: bool,
        items: &'v Value,
        additional_properties: Option<&'v Value>,
    },
    TupleItems {
        require_array: bool,
        min_items: Option<usize>,
        max_items: Option<usize>,
        items: &'v [Value],
        additional_items: Option<&'v Value>,
    },
    ContainsItems {
        require_array: bool,
        contains: &'v Value,
    },
}

/// `allOf` or `anyOf`.
#[derive(Clone, Copy)]
enum Junction {
    AllOf,
    AnyOf,
}

impl Junction {
    fn judge_kind(self, members: Vec<Rc<Judge>>) -> JudgeKind {
        match self {
            Self::AllOf => JudgeKind::AllOf(members),
            Self::AnyOf => JudgeKind::AnyOf(members),
        }
    }
}

/// What a definition body references.
#[derive(Clone)]
struct BodyReferences {
    /// The root definition names it references.
    names: Rc<[String]>,
    /// The generated definitions it references directly.
    builtins: Rc<[String]>,
    /// Whether it holds a reference other than to a root definition or an
    /// identifier, which resolve against the document it sits in.
    document_relative: bool,
}

#[derive(Clone)]
enum ClosedCondition {
    Closed(Option<Rc<Judge>>),
    NotClosed,
}

struct ClosedPrefix {
    scope: Scope,
    judge: Option<Rc<Judge>>,
}

struct PrefixJudge {
    prefix: Arc<EncodedPrefix>,
    closed: Option<ClosedPrefix>,
}

struct ScopeJudgeContext<'a, 's> {
    scope: ScopeView<'s>,
    conditions: &'a BTreeMap<String, Value>,
    expanding: &'a mut Vec<String>,
    closed_providers_ok: bool,
    local_cache: AHashMap<(&'s str, DefinitionSource), Option<Rc<Judge>>>,
}

/// The compiled parts of one generation's lint constraints.
pub(crate) struct LintValidators<'a> {
    providers: &'a BTreeMap<String, Value>,
    provider_names: AHashSet<&'a str>,
    builtins: AHashMap<String, Value>,
    references: RefCell<SourceMaps<BodyReferences>>,
    /// Whether each definition body is a valid draft-07 schema.
    meta_valid: RefCell<SourceMaps<bool>>,
    parts: RefCell<AHashMap<PartKey, Option<Rc<Judge>>>>,
    /// Judges for immutable condition definitions whose transitive references stay within
    /// `conditions` and `builtins` without document-relative pointers or collisions.
    closed_conditions: RefCell<AHashMap<String, ClosedCondition>>,
    /// Judges for immutable provider definitions whose transitive references stay within
    /// `providers` and unshadowed `builtins` without document-relative pointers or collisions.
    closed_providers: RefCell<AHashMap<String, ClosedCondition>>,
    /// Judges for unshadowed self-contained built-ins (such as `helm-truthy` / serialized helpers).
    unshadowed_builtins: RefCell<AHashMap<String, Option<Rc<Judge>>>>,
    providers_reference_external: OnceCell<bool>,
    shadowed_cache: Cell<Option<(usize, usize, bool)>>,
    prefixes: RefCell<AHashMap<usize, Rc<PrefixJudge>>>,
    next_judge_id: Cell<u64>,
    /// Cached verdicts for long-lived immutable lint documents keyed by `(instance_addr, judge_id)`.
    stable_verdicts: RefCell<FastPairMap<(usize, u64), bool>>,
    /// Reused scratch verdict map for ephemeral lint documents (such as created-floor clones).
    ephemeral_verdicts: RefCell<FastPairMap<(usize, u64), bool>>,
}

impl<'a> LintValidators<'a> {
    pub(crate) fn record_storage(&self) {
        let parts = self.parts.borrow();
        let references = self.references.borrow().len();
        tracing::info_span!(
            target: "helm_schema_gen::counters", "lint_validator_storage",
            parts = parts.len(), scope_names = parts.keys().map(|key|key.definitions.len()).sum::<usize>(),
            references, prefixes = self.prefixes.borrow().len(),
        ).in_scope(|| {});
    }

    pub(crate) fn new(providers: &'a BTreeMap<String, Value>) -> Self {
        let mut builtins: AHashMap<String, Value> =
            serialized_definition_bodies().into_iter().collect();
        builtins.insert(
            HELM_TRUTHY_DEFINITION_NAME.to_owned(),
            helm_truthy_definition_schema(),
        );
        let provider_names = providers.keys().map(String::as_str).collect();
        Self {
            providers,
            provider_names,
            builtins,
            references: RefCell::default(),
            meta_valid: RefCell::default(),
            parts: RefCell::new(AHashMap::new()),
            closed_conditions: RefCell::default(),
            closed_providers: RefCell::default(),
            unshadowed_builtins: RefCell::default(),
            providers_reference_external: OnceCell::new(),
            shadowed_cache: Cell::new(None),
            prefixes: RefCell::default(),
            next_judge_id: Cell::new(1),
            stable_verdicts: RefCell::default(),
            ephemeral_verdicts: RefCell::default(),
        }
    }

    pub(crate) fn release_compiled_parts(&mut self) {
        self.prefixes.get_mut().clear();
        self.closed_conditions.get_mut().clear();
        self.closed_providers.get_mut().clear();
        self.unshadowed_builtins.get_mut().clear();
        self.parts.get_mut().clear();
        self.stable_verdicts.get_mut().clear();
        self.ephemeral_verdicts.get_mut().clear();
        self.shadowed_cache.set(None);
    }

    /// Evaluates `validator` against an immutable lint document whose address remains valid
    /// until [`Self::release_compiled_parts`], reusing cached sub-judge verdicts.
    pub(crate) fn is_valid_stable(
        &self,
        validator: &ConstraintValidator,
        instance: &Value,
    ) -> bool {
        let addr = std::ptr::from_ref(instance).addr();
        let mut verdicts = self.stable_verdicts.borrow_mut();
        validator.evaluate(instance, |judge, instance| {
            judge.is_valid_cached(instance, addr, &mut verdicts)
        })
    }

    /// Evaluates `validator` against an ephemeral lint document, reusing a cleared scratch table.
    pub(crate) fn is_valid_ephemeral(
        &self,
        validator: &ConstraintValidator,
        instance: &Value,
    ) -> bool {
        let addr = std::ptr::from_ref(instance).addr();
        let mut verdicts = self.ephemeral_verdicts.borrow_mut();
        verdicts.clear();
        validator.evaluate(instance, |judge, instance| {
            judge.is_valid_cached(instance, addr, &mut verdicts)
        })
    }

    fn new_judge(&self, kind: JudgeKind) -> Rc<Judge> {
        let id = self.next_judge_id.get();
        self.next_judge_id.set(id + 1);
        Rc::new(Judge { id, kind })
    }

    /// The validator of `if condition then then_value`, or `None` when it
    /// does not compile.
    ///
    /// A constraint whose text or definitions hold a reference other than
    /// to a root definition, or an identifier, resolves it against its
    /// whole document, so it is compiled whole.
    #[tracing::instrument(skip_all, fields(definitions = tracing::field::Empty))]
    pub(crate) fn constraint_validator(
        &self,
        condition: &Value,
        then_value: &Value,
        conditions: &BTreeMap<String, Value>,
    ) -> Option<ConstraintValidator> {
        let providers_unshadowed = !self.providers_or_builtins_shadowed(conditions);
        if !self.providers_reference_external(conditions)
            && let Ok(condition_judge) =
                self.judge_closed(condition, conditions, &mut Vec::new(), providers_unshadowed)
        {
            if let Ok(then_judge) = self.judge_closed(
                then_value,
                conditions,
                &mut Vec::new(),
                providers_unshadowed,
            ) {
                return Some(ConstraintValidator(ConstraintJudge::Split {
                    condition: condition_judge?,
                    then: then_judge?,
                }));
            }
            let (then_scope, document_relative) =
                self.scope(&Value::Bool(true), then_value, conditions);
            if !document_relative {
                let then_judge = self.judge(
                    then_value,
                    ScopeView::Local(&then_scope),
                    conditions,
                    &mut Vec::new(),
                )?;
                return Some(ConstraintValidator(ConstraintJudge::Split {
                    condition: condition_judge?,
                    then: then_judge,
                }));
            }
        }
        let (scope, document_relative) = self.scope(condition, then_value, conditions);
        tracing::Span::current().record("definitions", scope.len());
        let scope = ScopeView::Local(&scope);
        if document_relative {
            let constraint = serde_json::json!({ "if": condition, "then": then_value });
            return Some(ConstraintValidator(ConstraintJudge::Whole(self.part(
                &constraint,
                scope,
                conditions,
            )?)));
        }
        let mut expanding = Vec::new();
        Some(ConstraintValidator(ConstraintJudge::Split {
            condition: self.judge(condition, scope, conditions, &mut expanding)?,
            then: self.judge(then_value, scope, conditions, &mut expanding)?,
        }))
    }

    /// Judges the legacy condition while reusing a prefix with closed reference scope.
    pub(crate) fn planned_constraint_validator(
        &self,
        condition: &SufficientCondition,
        then_value: &Value,
        conditions: &BTreeMap<String, Value>,
    ) -> Option<ConstraintValidator> {
        let flat = || {
            self.constraint_validator(
                &condition.flat_schema().into_value(),
                then_value,
                conditions,
            )
        };
        let Some((prefix, extras)) = condition.shared_lint_parts() else {
            return flat();
        };
        let prepared = self.prefix_judge(prefix, conditions);
        let Some(closed) = &prepared.closed else {
            return flat();
        };
        let extra_schema = extras.into_value();
        let providers_unshadowed = !self.providers_or_builtins_shadowed(conditions);
        if !self.providers_reference_external(conditions)
            && let Ok(extras_judge) = self.judge_closed(
                &extra_schema,
                conditions,
                &mut Vec::new(),
                providers_unshadowed,
            )
        {
            if let Ok(then_judge) = self.judge_closed(
                then_value,
                conditions,
                &mut Vec::new(),
                providers_unshadowed,
            ) {
                let prefix_judge = closed.judge.clone()?;
                return Some(ConstraintValidator(ConstraintJudge::Split {
                    condition: self.new_judge(JudgeKind::AllOf(vec![prefix_judge, extras_judge?])),
                    then: then_judge?,
                }));
            }
            let (then_scope, document_relative) =
                self.scope(&Value::Bool(true), then_value, conditions);
            if !document_relative {
                let prefix_judge = closed.judge.clone()?;
                let then_judge = self.judge(
                    then_value,
                    ScopeView::Local(&then_scope),
                    conditions,
                    &mut Vec::new(),
                )?;
                return Some(ConstraintValidator(ConstraintJudge::Split {
                    condition: self.new_judge(JudgeKind::AllOf(vec![prefix_judge, extras_judge?])),
                    then: then_judge,
                }));
            }
        }
        let (residual, document_relative) = self.scope(&extra_schema, then_value, conditions);
        if document_relative {
            return flat();
        }
        // The prefix introduces only immutable condition definitions and generated built-ins.
        // Keep those names visible to references reached from the rest of the constraint.
        let full_scope = ScopeView::WithPrefix {
            prefix: &closed.scope,
            residual: &residual,
        };
        let prefix_judge = closed.judge.clone()?;
        let mut expanding = Vec::new();
        let extras = self.judge(&extra_schema, full_scope, conditions, &mut expanding)?;
        let then = self.judge(then_value, full_scope, conditions, &mut expanding)?;
        Some(ConstraintValidator(ConstraintJudge::Split {
            condition: self.new_judge(JudgeKind::AllOf(vec![prefix_judge, extras])),
            then,
        }))
    }

    fn prefix_judge(
        &self,
        prefix: &Arc<EncodedPrefix>,
        conditions: &BTreeMap<String, Value>,
    ) -> Rc<PrefixJudge> {
        let address = Arc::as_ptr(prefix).addr();
        if let Some(cached) = self.prefixes.borrow().get(&address).cloned() {
            debug_assert!(Arc::ptr_eq(&cached.prefix, prefix));
            return cached;
        }
        let prepared = Rc::new(PrefixJudge {
            prefix: Arc::clone(prefix),
            closed: self.closed_prefix(&prefix.flat_schema().into_value(), conditions),
        });
        self.prefixes
            .borrow_mut()
            .insert(address, Rc::clone(&prepared));
        prepared
    }

    fn closed_prefix(
        &self,
        schema: &Value,
        conditions: &BTreeMap<String, Value>,
    ) -> Option<ClosedPrefix> {
        if !self.providers_reference_external(conditions)
            && let Ok(judge) = self.judge_closed(schema, conditions, &mut Vec::new(), false)
        {
            return Some(ClosedPrefix {
                scope: Scope::new(),
                judge,
            });
        }
        let (scope, document_relative) = self.scope(schema, &Value::Bool(true), conditions);
        if document_relative {
            return None;
        }
        let mut roots = Vec::new();
        if collect_references(schema, &mut roots)
            || roots.iter().any(|name| !scope.contains_key(name))
        {
            return None;
        }
        for (name, source) in &scope {
            // Built-in names and provider collisions may resolve differently in a wider scope.
            if self.provider_names.contains(name.as_str())
                || *source == DefinitionSource::Provider
                || (self.builtins.contains_key(name) && *source != DefinitionSource::Builtin)
            {
                return None;
            }
            let references = self.body_references(name, *source, conditions);
            if references.document_relative
                || references
                    .names
                    .iter()
                    .any(|referenced| !scope.contains_key(referenced))
            {
                return None;
            }
        }
        let judge = self.judge(
            schema,
            ScopeView::Local(&scope),
            conditions,
            &mut Vec::new(),
        );
        Some(ClosedPrefix { scope, judge })
    }

    /// Whether any provider definition references a definition outside `providers` and `builtins`.
    fn providers_reference_external(&self, conditions: &BTreeMap<String, Value>) -> bool {
        *self.providers_reference_external.get_or_init(|| {
            self.providers.keys().any(|name| {
                let references = self.body_references(name, DefinitionSource::Provider, conditions);
                references.document_relative
                    || references.names.iter().any(|referenced| {
                        !self.provider_names.contains(referenced.as_str())
                            && !references
                                .builtins
                                .iter()
                                .any(|builtin| builtin == referenced)
                    })
            })
        })
    }

    fn providers_or_builtins_shadowed(&self, conditions: &BTreeMap<String, Value>) -> bool {
        if conditions.is_empty() {
            return false;
        }
        let conditions_addr = std::ptr::from_ref(conditions).addr();
        let conditions_len = conditions.len();
        if let Some((cached_addr, cached_len, shadowed)) = self.shadowed_cache.get()
            && cached_addr == conditions_addr
            && (cached_len == conditions_len || shadowed)
        {
            return shadowed;
        }
        let shadowed = self
            .builtins
            .keys()
            .any(|name| conditions.contains_key(name))
            || if self.providers.len() <= conditions.len() {
                self.providers
                    .keys()
                    .any(|name| conditions.contains_key(name))
            } else {
                conditions
                    .keys()
                    .any(|name| self.provider_names.contains(name.as_str()))
            };
        self.shadowed_cache
            .set(Some((conditions_addr, conditions_len, shadowed)));
        shadowed
    }

    /// Compiles a schema using only cached closed definitions and unshadowed built-ins.
    ///
    /// Returns `Err(())` when any reference needs the full document scope.
    fn judge_closed(
        &self,
        schema: &Value,
        conditions: &BTreeMap<String, Value>,
        visiting: &mut Vec<String>,
        providers_unshadowed: bool,
    ) -> Result<Option<Rc<Judge>>, ()> {
        if let Some(target) = sole_root_reference(schema) {
            let target = target.as_ref();
            if conditions.contains_key(target) {
                return match self.closed_condition_judge(
                    target,
                    conditions,
                    visiting,
                    providers_unshadowed,
                ) {
                    ClosedCondition::Closed(judge) => Ok(judge),
                    ClosedCondition::NotClosed => Err(()),
                };
            }
            if providers_unshadowed
                && self.provider_names.contains(target)
                && !self.builtins.contains_key(target)
            {
                return match self.closed_provider_judge(
                    target,
                    conditions,
                    visiting,
                    providers_unshadowed,
                ) {
                    ClosedCondition::Closed(judge) => Ok(judge),
                    ClosedCondition::NotClosed => Err(()),
                };
            }
            if self.builtins.contains_key(target) && !self.provider_names.contains(target) {
                if let Some(cached) = self.unshadowed_builtins.borrow().get(target).cloned() {
                    return Ok(cached);
                }
                let result = self.part_closed(schema, conditions, providers_unshadowed)?;
                let body_refs = self.body_references(target, DefinitionSource::Builtin, conditions);
                if !body_refs.document_relative && body_refs.names.iter().all(|name| name == target)
                {
                    self.unshadowed_builtins
                        .borrow_mut()
                        .insert(target.to_owned(), result.clone());
                }
                return Ok(result);
            }
            return Err(());
        }
        let Some(structural) = structural_schema(schema) else {
            return self.part_closed(schema, conditions, providers_unshadowed);
        };
        self.judge_structural(structural, |child| {
            self.judge_closed(child, conditions, visiting, providers_unshadowed)
        })
    }

    fn judge_structural<'v, E>(
        &self,
        structural: StructuralSchema<'v>,
        mut compile: impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
    ) -> Result<Option<Rc<Judge>>, E> {
        let Some(kind) = compile_structural_kind(structural, &mut compile)? else {
            return Ok(None);
        };
        Ok(Some(self.new_judge(kind)))
    }

    fn closed_condition_judge(
        &self,
        name: &str,
        conditions: &BTreeMap<String, Value>,
        visiting: &mut Vec<String>,
        providers_unshadowed: bool,
    ) -> ClosedCondition {
        if let Some(cached) = self.closed_conditions.borrow().get(name).cloned() {
            return cached;
        }
        if visiting.iter().any(|active| active == name) {
            return ClosedCondition::NotClosed;
        }
        let Some(body) = conditions.get(name) else {
            return ClosedCondition::NotClosed;
        };
        if self.provider_names.contains(name)
            || self.builtins.contains_key(name)
            || !self.body_meta_valid(name, DefinitionSource::Condition, conditions)
        {
            self.closed_conditions
                .borrow_mut()
                .insert(name.to_owned(), ClosedCondition::NotClosed);
            return ClosedCondition::NotClosed;
        }
        let references = self.body_references(name, DefinitionSource::Condition, conditions);
        let closed_refs = !references.document_relative
            && references.names.iter().all(|referenced| {
                if references
                    .builtins
                    .iter()
                    .any(|builtin| builtin == referenced)
                {
                    !self.provider_names.contains(referenced.as_str())
                        && !conditions.contains_key(referenced)
                } else {
                    conditions.contains_key(referenced)
                        && !self.provider_names.contains(referenced.as_str())
                        && !self.builtins.contains_key(referenced)
                }
            });
        if !closed_refs {
            self.closed_conditions
                .borrow_mut()
                .insert(name.to_owned(), ClosedCondition::NotClosed);
            return ClosedCondition::NotClosed;
        }
        visiting.push(name.to_owned());
        let compiled = self.judge_closed(body, conditions, visiting, providers_unshadowed);
        visiting.pop();
        let entry = match compiled {
            Ok(judge) => ClosedCondition::Closed(judge),
            Err(()) => ClosedCondition::NotClosed,
        };
        self.closed_conditions
            .borrow_mut()
            .insert(name.to_owned(), entry.clone());
        entry
    }

    fn closed_provider_judge(
        &self,
        name: &str,
        conditions: &BTreeMap<String, Value>,
        visiting: &mut Vec<String>,
        providers_unshadowed: bool,
    ) -> ClosedCondition {
        if let Some(cached) = self.closed_providers.borrow().get(name).cloned() {
            return cached;
        }
        if visiting.iter().any(|active| active == name) {
            return ClosedCondition::NotClosed;
        }
        let Some(body) = self.providers.get(name) else {
            return ClosedCondition::NotClosed;
        };
        if self.builtins.contains_key(name)
            || conditions.contains_key(name)
            || !self.body_meta_valid(name, DefinitionSource::Provider, conditions)
        {
            self.closed_providers
                .borrow_mut()
                .insert(name.to_owned(), ClosedCondition::NotClosed);
            return ClosedCondition::NotClosed;
        }
        let references = self.body_references(name, DefinitionSource::Provider, conditions);
        let closed_refs = !references.document_relative
            && references.names.iter().all(|referenced| {
                if references
                    .builtins
                    .iter()
                    .any(|builtin| builtin == referenced)
                {
                    !self.provider_names.contains(referenced.as_str())
                        && !conditions.contains_key(referenced)
                } else {
                    self.provider_names.contains(referenced.as_str())
                        && !self.builtins.contains_key(referenced)
                        && !conditions.contains_key(referenced)
                }
            });
        if !closed_refs {
            self.closed_providers
                .borrow_mut()
                .insert(name.to_owned(), ClosedCondition::NotClosed);
            return ClosedCondition::NotClosed;
        }
        visiting.push(name.to_owned());
        let compiled = self.judge_closed(body, conditions, visiting, providers_unshadowed);
        visiting.pop();
        let entry = match compiled {
            Ok(judge) => ClosedCondition::Closed(judge),
            Err(()) => ClosedCondition::NotClosed,
        };
        self.closed_providers
            .borrow_mut()
            .insert(name.to_owned(), entry.clone());
        entry
    }

    fn part_closed(
        &self,
        schema: &Value,
        conditions: &BTreeMap<String, Value>,
        providers_unshadowed: bool,
    ) -> Result<Option<Rc<Judge>>, ()> {
        let mut referenced = Vec::new();
        if collect_references(schema, &mut referenced) {
            return Err(());
        }
        let mut reached = BTreeMap::new();
        for name in &referenced {
            if self.references_builtin(schema, name)
                && !self.provider_names.contains(name.as_str())
                && !conditions.contains_key(name)
            {
                reached.insert(name.clone(), DefinitionSource::Builtin);
            } else if conditions.contains_key(name)
                && !self.provider_names.contains(name.as_str())
                && !self.builtins.contains_key(name)
            {
                reached.insert(name.clone(), DefinitionSource::Condition);
            } else if providers_unshadowed
                && self.provider_names.contains(name.as_str())
                && !self.builtins.contains_key(name)
                && !conditions.contains_key(name)
            {
                reached.insert(name.clone(), DefinitionSource::Provider);
            } else {
                return Err(());
            }
        }
        let mut pending: Vec<(String, DefinitionSource)> =
            reached.iter().map(|(k, v)| (k.clone(), *v)).collect();
        while let Some((name, source)) = pending.pop() {
            let body_refs = self.body_references(&name, source, conditions);
            if body_refs.document_relative {
                return Err(());
            }
            for target in body_refs.names.iter() {
                let target_source = if body_refs.builtins.iter().any(|builtin| builtin == target) {
                    if self.provider_names.contains(target.as_str())
                        || conditions.contains_key(target)
                    {
                        return Err(());
                    }
                    DefinitionSource::Builtin
                } else if source == DefinitionSource::Condition
                    && conditions.contains_key(target)
                    && !self.provider_names.contains(target.as_str())
                    && !self.builtins.contains_key(target)
                {
                    DefinitionSource::Condition
                } else if providers_unshadowed
                    && source == DefinitionSource::Provider
                    && self.provider_names.contains(target.as_str())
                    && !self.builtins.contains_key(target)
                    && !conditions.contains_key(target)
                {
                    DefinitionSource::Provider
                } else {
                    return Err(());
                };
                if !reached.contains_key(target) {
                    reached.insert(target.clone(), target_source);
                    pending.push((target.clone(), target_source));
                }
            }
        }
        let key = PartKey {
            schema: schema.to_string(),
            definitions: reached.into_iter().collect(),
        };
        if let Some(judge) = self.parts.borrow().get(&key) {
            return Ok(judge.clone());
        }
        let mut definitions = serde_json::Map::new();
        for (name, source) in &key.definitions {
            if let Some(body) = self.body(name, *source, conditions) {
                definitions.insert(name.clone(), body.clone());
            }
        }
        let judge = compile_part(schema, definitions)
            .map(|validator| self.new_judge(JudgeKind::Part(validator)));
        self.parts.borrow_mut().insert(key, judge.clone());
        Ok(judge)
    }

    /// The definitions of the constraint's document: the provider and the
    /// condition definitions it reaches, each within its own map, the
    /// condition's taking precedence, and the generated built-ins reached
    /// by those definitions or the constraint itself; and whether the constraint
    /// or one of them is document-relative (see [`BodyReferences`]).
    fn scope(
        &self,
        condition: &Value,
        then_value: &Value,
        conditions: &BTreeMap<String, Value>,
    ) -> (Scope, bool) {
        let mut referenced = Vec::new();
        let mut document_relative = collect_references(condition, &mut referenced);
        document_relative |= collect_references(then_value, &mut referenced);
        let mut scope = Scope::new();
        for (source, definitions) in [
            (DefinitionSource::Provider, self.providers),
            (DefinitionSource::Condition, conditions),
        ] {
            let mut reached = BTreeSet::new();
            let mut pending = Vec::new();
            for name in &referenced {
                if definitions.contains_key(name) && reached.insert(name.clone()) {
                    pending.push(name.clone());
                }
            }
            while let Some(name) = pending.pop() {
                for referenced in self.body_references(&name, source, conditions).names.iter() {
                    if definitions.contains_key(referenced) && reached.insert(referenced.clone()) {
                        pending.push(referenced.clone());
                    }
                }
            }
            for name in reached {
                scope.insert(name, source);
            }
        }
        let mut builtins = Scope::new();
        for name in referenced {
            if !builtins.contains_key(&name)
                && (self.references_builtin(condition, &name)
                    || self.references_builtin(then_value, &name))
            {
                builtins.insert(name, DefinitionSource::Builtin);
            }
        }
        for (name, source) in &scope {
            for builtin in self
                .body_references(name, *source, conditions)
                .builtins
                .iter()
            {
                builtins.insert(builtin.clone(), DefinitionSource::Builtin);
            }
        }
        scope.extend(builtins);
        document_relative |= scope.iter().any(|(name, source)| {
            self.body_references(name, *source, conditions)
                .document_relative
        });
        (scope, document_relative)
    }

    fn judge(
        &self,
        schema: &Value,
        scope: ScopeView<'_>,
        conditions: &BTreeMap<String, Value>,
        expanding: &mut Vec<String>,
    ) -> Option<Rc<Judge>> {
        let closed_providers_ok = !self.providers_or_builtins_shadowed(conditions);
        let mut context = ScopeJudgeContext {
            scope,
            conditions,
            expanding,
            closed_providers_ok,
            local_cache: AHashMap::new(),
        };
        let mut hit_expanding = false;
        self.judge_in_scope(schema, &mut context, &mut hit_expanding)
    }

    fn judge_in_scope(
        &self,
        schema: &Value,
        context: &mut ScopeJudgeContext<'_, '_>,
        hit_expanding: &mut bool,
    ) -> Option<Rc<Judge>> {
        if let Some((name, source)) =
            self.expandable_reference(schema, context.scope, context.conditions, context.expanding)
        {
            if let Some(cached) = context.local_cache.get(&(name, source)) {
                return cached.clone();
            }
            if source == DefinitionSource::Condition
                && let ClosedCondition::Closed(judge) =
                    self.closed_condition_judge(name, context.conditions, &mut Vec::new(), false)
            {
                context.local_cache.insert((name, source), judge.clone());
                return judge;
            }
            if context.closed_providers_ok
                && source == DefinitionSource::Provider
                && let ClosedCondition::Closed(judge) =
                    self.closed_provider_judge(name, context.conditions, &mut Vec::new(), true)
            {
                context.local_cache.insert((name, source), judge.clone());
                return judge;
            }
            let key = self.part_key(schema, context.scope, context.conditions);
            if let Some(judge) = self.parts.borrow().get(&key) {
                context.local_cache.insert((name, source), judge.clone());
                return judge.clone();
            }
            let body = self.body(name, source, context.conditions)?;
            context.expanding.push(name.to_string());
            let mut child_hit_expanding = false;
            let judge = self.judge_in_scope(body, context, &mut child_hit_expanding);
            context.expanding.pop();
            self.parts.borrow_mut().insert(key, judge.clone());
            if child_hit_expanding {
                *hit_expanding = true;
            } else {
                context.local_cache.insert((name, source), judge.clone());
            }
            return judge;
        }
        if !context.expanding.is_empty()
            && let Some(target) = sole_root_reference(schema)
            && context
                .expanding
                .iter()
                .any(|active| active == target.as_ref())
        {
            *hit_expanding = true;
        }
        let Some(structural) = structural_schema(schema) else {
            return self.part(schema, context.scope, context.conditions);
        };
        let Ok(judge) = self.judge_structural::<std::convert::Infallible>(structural, |child| {
            Ok(self.judge_in_scope(child, context, hit_expanding))
        });
        judge
    }

    fn part(
        &self,
        schema: &Value,
        scope: ScopeView<'_>,
        conditions: &BTreeMap<String, Value>,
    ) -> Option<Rc<Judge>> {
        let key = self.part_key(schema, scope, conditions);
        if let Some(judge) = self.parts.borrow().get(&key) {
            return judge.clone();
        }
        let mut definitions = serde_json::Map::new();
        for (name, source) in &key.definitions {
            if let Some(body) = self.body(name, *source, conditions) {
                definitions.insert(name.clone(), body.clone());
            }
        }
        let judge = compile_part(schema, definitions)
            .map(|validator| self.new_judge(JudgeKind::Part(validator)));
        self.parts.borrow_mut().insert(key, judge.clone());
        judge
    }

    /// `schema`'s text and the definitions of `scope` it reaches.
    fn part_key(
        &self,
        schema: &Value,
        scope: ScopeView<'_>,
        conditions: &BTreeMap<String, Value>,
    ) -> PartKey {
        let mut referenced = Vec::new();
        collect_references(schema, &mut referenced);
        let mut reached = BTreeMap::new();
        let mut pending = Vec::new();
        for name in referenced {
            if let Some(source) = scope.get(&name)
                && !reached.contains_key(&name)
            {
                reached.insert(name.clone(), source);
                pending.push((name, source));
            }
        }
        while let Some((name, source)) = pending.pop() {
            for referenced in self.body_references(&name, source, conditions).names.iter() {
                if let Some(source) = scope.get(referenced)
                    && !reached.contains_key(referenced)
                {
                    reached.insert(referenced.clone(), source);
                    pending.push((referenced.clone(), source));
                }
            }
        }
        PartKey {
            schema: schema.to_string(),
            definitions: reached.into_iter().collect(),
        }
    }

    fn body<'v>(
        &'v self,
        name: &str,
        source: DefinitionSource,
        conditions: &'v BTreeMap<String, Value>,
    ) -> Option<&'v Value> {
        match source {
            DefinitionSource::Provider => self.providers.get(name),
            DefinitionSource::Condition => conditions.get(name),
            DefinitionSource::Builtin => self.builtins.get(name),
        }
    }

    fn body_references(
        &self,
        name: &str,
        source: DefinitionSource,
        conditions: &BTreeMap<String, Value>,
    ) -> BodyReferences {
        if let Some(references) = self.references.borrow().map(source).get(name) {
            return references.clone();
        }
        let mut names = Vec::new();
        let mut builtins = Vec::new();
        let document_relative = self.body(name, source, conditions).is_some_and(|body| {
            let relative = collect_references(body, &mut names);
            for name in &names {
                if !builtins.contains(name) && self.references_builtin(body, name) {
                    builtins.push(name.clone());
                }
            }
            relative
        });
        let references = BodyReferences {
            names: Rc::from(names),
            builtins: Rc::from(builtins),
            document_relative,
        };
        self.references
            .borrow_mut()
            .map_mut(source)
            .insert(name.to_owned(), references.clone());
        references
    }

    fn references_builtin(&self, schema: &Value, name: &str) -> bool {
        if name == HELM_TRUTHY_DEFINITION_NAME {
            return value_references_helm_truthy(schema);
        }
        self.builtins.contains_key(name) && references_serialized_schema(schema, name)
    }

    /// The definition a sole `$ref` names when the constraint's document
    /// holds it, it is not already being expanded, and its body is a valid
    /// draft-07 schema: the document's definitions are never meta-validated,
    /// while an expanded body is compiled as a schema of its own.
    fn expandable_reference<'s>(
        &self,
        schema: &Value,
        scope: ScopeView<'s>,
        conditions: &BTreeMap<String, Value>,
        expanding: &[String],
    ) -> Option<(&'s str, DefinitionSource)> {
        let Value::Object(object) = schema else {
            return None;
        };
        let (keyword, Value::String(reference)) = object.iter().next()? else {
            return None;
        };
        if object.len() != 1 || keyword != "$ref" {
            return None;
        }
        let target = root_definition_reference_name(reference)?;
        if expanding.iter().any(|active| active == target.as_ref()) {
            return None;
        }
        let (name, source) = scope.get_key_value(target.as_ref())?;
        if *source == DefinitionSource::Builtin {
            return None;
        }
        self.body_meta_valid(name, *source, conditions)
            .then_some((name.as_str(), *source))
    }

    fn body_meta_valid(
        &self,
        name: &str,
        source: DefinitionSource,
        conditions: &BTreeMap<String, Value>,
    ) -> bool {
        if let Some(valid) = self.meta_valid.borrow().map(source).get(name) {
            return *valid;
        }
        let valid = self.body(name, source, conditions).is_some_and(|body| {
            fast_draft7_meta_valid(body) || jsonschema::draft7::meta::is_valid(body)
        });
        self.meta_valid
            .borrow_mut()
            .map_mut(source)
            .insert(name.to_owned(), valid);
        valid
    }
}

fn root_definition_reference_name(reference: &str) -> Option<Cow<'_, str>> {
    let parsed = helm_schema_json_schema_walk::parse_definition_reference_parts(reference)?;
    parsed.suffix.is_empty().then_some(parsed.name)
}

fn sole_root_reference(schema: &Value) -> Option<Cow<'_, str>> {
    let Value::Object(object) = schema else {
        return None;
    };
    let (keyword, Value::String(reference)) = object.iter().next()? else {
        return None;
    };
    if object.len() != 1 || keyword != "$ref" {
        return None;
    }
    root_definition_reference_name(reference)
}

fn is_unique_string_array(items: &[Value]) -> bool {
    if items.len() <= 1 {
        return items.first().is_none_or(Value::is_string);
    }
    if items.len() <= 16 {
        for (idx, item) in items.iter().enumerate() {
            let Some(text) = item.as_str() else {
                return false;
            };
            for prev in items.get(..idx).unwrap_or_default() {
                if prev.as_str() == Some(text) {
                    return false;
                }
            }
        }
        return true;
    }
    let mut seen = AHashSet::with_capacity(items.len());
    items
        .iter()
        .all(|item| item.as_str().is_some_and(|text| seen.insert(text)))
}

fn is_fast_valid_enum(items: &[Value]) -> bool {
    if items.is_empty() {
        return false;
    }
    if items.len() == 1 {
        return true;
    }
    if items.len() > 16 {
        return false;
    }
    for (idx, item) in items.iter().enumerate() {
        if !matches!(item, Value::Null | Value::Bool(_) | Value::String(_)) {
            return false;
        }
        for prev in items.get(..idx).unwrap_or_default() {
            if prev == item {
                return false;
            }
        }
    }
    true
}

/// Conservative zero-allocation fast proof that `schema` satisfies the Draft-07 meta-schema
/// without invoking `jsonschema::draft7::meta::is_valid`; returns `false` for any keyword
/// requiring regex compilation, URI-reference parsing, or general JSON uniqueness checking.
fn fast_draft7_meta_valid(schema: &Value) -> bool {
    let object = match schema {
        Value::Bool(_) => return true,
        Value::Object(object) => object,
        _ => return false,
    };
    for (key, value) in object {
        let ok = match key.as_str() {
            "$ref" => value.as_str().is_some_and(|reference| {
                reference
                    .strip_prefix("#/definitions/")
                    .is_some_and(|rest| {
                        rest.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'~')
                        })
                    })
            }),
            "type" => parse_type_mask(value).is_some(),
            "const" | "default" => true,
            "description" | "title" | "$comment" | "format" => value.is_string(),
            "readOnly" | "writeOnly" | "uniqueItems" => value.is_boolean(),
            "examples" => value.is_array(),
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" => value.as_u64().is_some(),
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => value.is_number(),
            "multipleOf" => value
                .as_f64()
                .is_some_and(|divisor| divisor > 0.0 && divisor.is_finite()),
            "required" => value
                .as_array()
                .is_some_and(|items| is_unique_string_array(items)),
            "enum" => value
                .as_array()
                .is_some_and(|items| is_fast_valid_enum(items)),
            "allOf" | "anyOf" | "oneOf" => value
                .as_array()
                .is_some_and(|items| !items.is_empty() && items.iter().all(fast_draft7_meta_valid)),
            "not"
            | "if"
            | "then"
            | "else"
            | "additionalProperties"
            | "additionalItems"
            | "contains"
            | "propertyNames" => fast_draft7_meta_valid(value),
            "items" => match value {
                Value::Array(items) => {
                    !items.is_empty() && items.iter().all(fast_draft7_meta_valid)
                }
                other => fast_draft7_meta_valid(other),
            },
            "properties" | "definitions" => value
                .as_object()
                .is_some_and(|map| map.values().all(fast_draft7_meta_valid)),
            other => other.starts_with("x-"),
        };
        if !ok {
            return false;
        }
    }
    true
}

#[tracing::instrument(skip_all, fields(definitions = definitions.len()))]
fn compile_part(
    schema: &Value,
    definitions: serde_json::Map<String, Value>,
) -> Option<jsonschema::Validator> {
    let document = Value::Object(serde_json::Map::from_iter([
        (
            "$schema".to_string(),
            Value::String(helm_schema_json_schema_walk::GENERATED_SCHEMA_URI.to_string()),
        ),
        (
            helm_schema_json_schema_walk::GENERATED_DEFINITIONS
                .as_str()
                .to_string(),
            Value::Object(definitions),
        ),
        ("allOf".to_string(), Value::Array(vec![schema.clone()])),
    ]));
    jsonschema::validator_for(&document).ok()
}

fn is_schema_value(value: &Value) -> bool {
    value.is_object() || value.is_boolean()
}

fn is_trivial_true_schema(value: &Value) -> bool {
    matches!(value, Value::Bool(true)) || value.as_object().is_some_and(serde_json::Map::is_empty)
}

fn structural_schema(schema: &Value) -> Option<StructuralSchema<'_>> {
    match schema {
        Value::Bool(value) => return Some(StructuralSchema::Bool(*value)),
        Value::Object(_) => {}
        _ => return None,
    }
    let object = schema.as_object()?;
    if object.is_empty() {
        return Some(StructuralSchema::Bool(true));
    }
    if object.len() == 1 {
        let (keyword, value) = object.iter().next()?;
        match (keyword.as_str(), value) {
            ("type", value) => {
                if let Some(mask) = parse_type_mask(value) {
                    return Some(StructuralSchema::TypeMask(mask));
                }
            }
            ("const", Value::Null) => return Some(StructuralSchema::ConstNull),
            ("const", Value::Bool(expected)) => {
                return Some(StructuralSchema::ConstBool(*expected));
            }
            ("const", Value::String(expected)) => {
                return Some(StructuralSchema::ConstString(expected.as_str()));
            }
            ("allOf", Value::Array(members))
                if !members.is_empty() && members.iter().all(is_schema_value) =>
            {
                return Some(StructuralSchema::Junction(Junction::AllOf, members));
            }
            ("anyOf", Value::Array(members))
                if !members.is_empty() && members.iter().all(is_schema_value) =>
            {
                return Some(StructuralSchema::Junction(Junction::AnyOf, members));
            }
            ("not", inner) if is_schema_value(inner) => {
                return Some(StructuralSchema::Not(inner));
            }
            _ => {}
        }
    }
    if object.contains_key("if")
        && (object.contains_key("then") || object.contains_key("else"))
        && object
            .keys()
            .all(|keyword| matches!(keyword.as_str(), "if" | "then" | "else"))
        && object.values().all(is_schema_value)
    {
        return Some(StructuralSchema::IfThenElse {
            condition: object.get("if")?,
            then: object.get("then"),
            else_: object.get("else"),
        });
    }
    if let Some(items) = object.get("items") {
        return structural_items_schema(object, items);
    }
    if let Some(contains) = object.get("contains")
        && is_schema_value(contains)
        && object
            .keys()
            .all(|keyword| matches!(keyword.as_str(), "type" | "contains"))
    {
        let require_array = match object.get("type") {
            Some(Value::String(kind)) if kind == "array" => true,
            Some(_) => return None,
            None => false,
        };
        return Some(StructuralSchema::ContainsItems {
            require_array,
            contains,
        });
    }
    if object.keys().all(|keyword| {
        matches!(
            keyword.as_str(),
            "type" | "required" | "properties" | "additionalProperties" | "propertyNames"
        )
    }) {
        return structural_object_schema(object);
    }
    None
}

enum CompiledBranch {
    Absent,
    Present(Rc<Judge>),
    Unclosed,
}

fn compile_structural_kind<'v, E>(
    structural: StructuralSchema<'v>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<Option<JudgeKind>, E> {
    let kind = match structural {
        StructuralSchema::Bool(value) => JudgeKind::Bool(value),
        StructuralSchema::TypeMask(mask) => JudgeKind::TypeMask(mask),
        StructuralSchema::ConstNull => JudgeKind::ConstNull,
        StructuralSchema::ConstBool(value) => JudgeKind::ConstBool(value),
        StructuralSchema::ConstString(value) => JudgeKind::ConstString(value.to_owned()),
        StructuralSchema::Not(inner) => {
            let Some(inner) = compile(inner)? else {
                return Ok(None);
            };
            JudgeKind::Not(inner)
        }
        StructuralSchema::Junction(junction, members) => {
            let mut judges = Vec::with_capacity(members.len());
            for member in members {
                let Some(judge) = compile(member)? else {
                    return Ok(None);
                };
                judges.push(judge);
            }
            junction.judge_kind(judges)
        }
        StructuralSchema::IfThenElse {
            condition,
            then,
            else_,
        } => {
            return compile_if_then_else_judge(condition, then, else_, compile);
        }
        StructuralSchema::ObjectProperties {
            require_object,
            required,
            properties,
            additional_properties,
            property_names,
        } => {
            return compile_object_properties_judge(
                require_object,
                required,
                properties,
                additional_properties,
                property_names,
                compile,
            );
        }
        StructuralSchema::CollectionItems {
            require_array,
            items,
            additional_properties,
        } => {
            return compile_collection_items_judge(
                require_array,
                items,
                additional_properties,
                compile,
            );
        }
        StructuralSchema::TupleItems {
            require_array,
            min_items,
            max_items,
            items,
            additional_items,
        } => {
            return compile_tuple_items_judge(
                require_array,
                min_items,
                max_items,
                items,
                additional_items,
                compile,
            );
        }
        StructuralSchema::ContainsItems {
            require_array,
            contains,
        } => {
            let Some(contains) = compile(contains)? else {
                return Ok(None);
            };
            JudgeKind::ContainsItems {
                require_array,
                contains,
            }
        }
    };
    Ok(Some(kind))
}

fn compile_if_then_else_judge<'v, E>(
    condition: &'v Value,
    then: Option<&'v Value>,
    else_: Option<&'v Value>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<Option<JudgeKind>, E> {
    let Some(condition) = compile(condition)? else {
        return Ok(None);
    };
    let then = match compile_optional_judge(then, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    let else_ = match compile_optional_judge(else_, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    Ok(Some(JudgeKind::IfThenElse {
        condition,
        then,
        else_,
    }))
}

fn compile_object_properties_judge<'v, E>(
    require_object: bool,
    required: Vec<String>,
    properties: Vec<(&'v str, &'v Value)>,
    additional_properties: Option<&'v Value>,
    property_names: Option<&'v Value>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<Option<JudgeKind>, E> {
    let mut compiled_properties = Vec::with_capacity(properties.len());
    for (name, child) in properties {
        let Some(judge) = compile(child)? else {
            return Ok(None);
        };
        compiled_properties.push((name.to_owned(), judge));
    }
    compiled_properties.sort_by(|left, right| left.0.cmp(&right.0));
    let additional_properties = match compile_optional_judge(additional_properties, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    let property_names = match compile_optional_judge(property_names, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    Ok(Some(JudgeKind::ObjectProperties {
        require_object,
        required,
        properties: compiled_properties,
        additional_properties,
        property_names,
    }))
}

fn compile_collection_items_judge<'v, E>(
    require_array: bool,
    items: &'v Value,
    additional_properties: Option<&'v Value>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<Option<JudgeKind>, E> {
    let Some(items) = compile(items)? else {
        return Ok(None);
    };
    let additional_properties = match compile_optional_judge(additional_properties, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    Ok(Some(JudgeKind::CollectionItems {
        require_array,
        items,
        additional_properties,
    }))
}

fn compile_tuple_items_judge<'v, E>(
    require_array: bool,
    min_items: Option<usize>,
    max_items: Option<usize>,
    items: &'v [Value],
    additional_items: Option<&'v Value>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<Option<JudgeKind>, E> {
    let mut compiled_items = Vec::with_capacity(items.len());
    for item in items {
        let Some(judge) = compile(item)? else {
            return Ok(None);
        };
        compiled_items.push(judge);
    }
    let additional_items = match compile_optional_judge(additional_items, compile)? {
        CompiledBranch::Absent => None,
        CompiledBranch::Present(judge) => Some(judge),
        CompiledBranch::Unclosed => return Ok(None),
    };
    Ok(Some(JudgeKind::TupleItems {
        require_array,
        min_items,
        max_items,
        items: compiled_items,
        additional_items,
    }))
}

fn structural_items_schema<'v>(
    object: &'v serde_json::Map<String, Value>,
    items: &'v Value,
) -> Option<StructuralSchema<'v>> {
    if let Value::Array(tuple_items) = items
        && !tuple_items.is_empty()
        && tuple_items.iter().all(is_schema_value)
        && object.keys().all(|keyword| {
            matches!(
                keyword.as_str(),
                "type" | "minItems" | "maxItems" | "items" | "additionalItems"
            )
        })
    {
        let require_array = match object.get("type") {
            Some(Value::String(kind)) if kind == "array" => true,
            Some(_) => return None,
            None => false,
        };
        let min_items = match object.get("minItems") {
            Some(value) => Some(usize::try_from(value.as_u64()?).ok()?),
            None => None,
        };
        let max_items = match object.get("maxItems") {
            Some(value) => Some(usize::try_from(value.as_u64()?).ok()?),
            None => None,
        };
        let additional_items = match object.get("additionalItems") {
            Some(extra) if is_schema_value(extra) => {
                (!is_trivial_true_schema(extra)).then_some(extra)
            }
            Some(_) => return None,
            None => None,
        };
        return Some(StructuralSchema::TupleItems {
            require_array,
            min_items,
            max_items,
            items: tuple_items,
            additional_items,
        });
    }
    if object
        .keys()
        .all(|keyword| matches!(keyword.as_str(), "type" | "items" | "additionalProperties"))
    {
        let require_array = match object.get("type") {
            Some(Value::String(kind)) if kind == "array" => true,
            Some(_) => return None,
            None => false,
        };
        if !is_schema_value(items) {
            return None;
        }
        let additional_properties = match object.get("additionalProperties") {
            Some(_) if require_array => return None,
            Some(extra) if is_schema_value(extra) => {
                (!is_trivial_true_schema(extra)).then_some(extra)
            }
            Some(_) => return None,
            None => None,
        };
        return Some(StructuralSchema::CollectionItems {
            require_array,
            items,
            additional_properties,
        });
    }
    None
}

fn compile_optional_judge<'v, E>(
    branch: Option<&'v Value>,
    compile: &mut impl FnMut(&'v Value) -> Result<Option<Rc<Judge>>, E>,
) -> Result<CompiledBranch, E> {
    match branch {
        Some(schema) => {
            Ok(compile(schema)?.map_or(CompiledBranch::Unclosed, CompiledBranch::Present))
        }
        None => Ok(CompiledBranch::Absent),
    }
}

fn structural_object_schema(
    object: &serde_json::Map<String, Value>,
) -> Option<StructuralSchema<'_>> {
    let require_object = match object.get("type") {
        Some(Value::String(kind)) if kind == "object" => true,
        Some(_) => return None,
        None => false,
    };
    let mut required = Vec::new();
    if let Some(value) = object.get("required") {
        let Value::Array(items) = value else {
            return None;
        };
        if items.len() == 1 {
            let name = items.first()?.as_str()?;
            required.push(name.to_owned());
        } else if items.len() > 1 {
            let mut seen = BTreeSet::new();
            required.reserve(items.len());
            for item in items {
                let name = item.as_str()?;
                if !seen.insert(name) {
                    return None;
                }
                required.push(name.to_owned());
            }
        }
    }
    let mut properties = Vec::new();
    if let Some(value) = object.get("properties") {
        let Value::Object(entries) = value else {
            return None;
        };
        for (name, child) in entries {
            if !is_schema_value(child) {
                return None;
            }
            properties.push((name.as_str(), child));
        }
    }
    let additional_properties = match object.get("additionalProperties") {
        Some(extra) if is_schema_value(extra) => (!is_trivial_true_schema(extra)).then_some(extra),
        Some(_) => return None,
        None => None,
    };
    let property_names = match object.get("propertyNames") {
        Some(names) if is_schema_value(names) => (!is_trivial_true_schema(names)).then_some(names),
        Some(_) => return None,
        None => None,
    };
    Some(StructuralSchema::ObjectProperties {
        require_object,
        required,
        properties,
        additional_properties,
        property_names,
    })
}

/// Adds every root definition name a `$ref` below `value` names, at any
/// position; returns whether `value` is document-relative: it holds another
/// `$ref`, or an `$id` or `id` identifier.
fn collect_references(value: &Value, names: &mut Vec<String>) -> bool {
    match value {
        Value::Object(object) => {
            let mut document_relative = false;
            for (key, child) in object {
                match (key.as_str(), child) {
                    ("$id" | "id", Value::String(_)) => {
                        document_relative = true;
                    }
                    ("$ref", Value::String(reference)) => {
                        match helm_schema_json_schema_walk::parse_definition_reference_parts(
                            reference,
                        ) {
                            Some(parsed) => names.push(parsed.name.into_owned()),
                            None => document_relative = true,
                        }
                    }
                    (_, Value::Object(_) | Value::Array(_)) => {
                        document_relative |= collect_references(child, names);
                    }
                    _ => {}
                }
            }
            document_relative
        }
        Value::Array(items) => {
            let mut document_relative = false;
            for item in items {
                if matches!(item, Value::Object(_) | Value::Array(_)) {
                    document_relative |= collect_references(item, names);
                }
            }
            document_relative
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}

#[cfg(test)]
#[path = "tests/lint_validator_memory.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/planned_lint_validators.rs"]
mod planned_lint_validators;
