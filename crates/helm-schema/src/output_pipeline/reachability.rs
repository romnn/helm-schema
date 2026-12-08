use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};

use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, parse_definition_reference_parts,
};
use serde_json::Value;

#[derive(Default)]
struct FastRefHasher(u64);

impl Hasher for FastRefHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut acc = self.0 ^ 0x2d35_8dcc_aa6c_78a5;
        let (chunks, tail) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            acc = (acc ^ u64::from_le_bytes(chunk)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        for &byte in tail {
            acc = (acc ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = acc ^ (acc >> 32);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        let v = u64::try_from(value).unwrap_or(u64::MAX);
        self.0 = (self.0 ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type FastRefMap<K, V> = HashMap<K, V, BuildHasherDefault<FastRefHasher>>;
type FastRefSet<T> = HashSet<T, BuildHasherDefault<FastRefHasher>>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefinitionId {
    keyword: String,
    name: String,
}

#[derive(Debug, Default)]
pub(crate) struct OwnedDefinitions {
    names: BTreeSet<DefinitionId>,
    generated_keyword: Option<DefinitionsKeyword>,
}

pub(crate) struct DefinitionSnapshot {
    original: BTreeMap<DefinitionId, Value>,
    generated_keyword: Option<DefinitionsKeyword>,
}

impl OwnedDefinitions {
    pub(crate) fn generated(schema: &Value) -> Self {
        Self {
            names: root_definitions(schema).into_keys().collect(),
            generated_keyword: DefinitionsKeyword::existing_in(schema),
        }
    }

    pub(crate) fn capture(schema: &Value) -> DefinitionSnapshot {
        DefinitionSnapshot {
            generated_keyword: DefinitionsKeyword::existing_in(schema),
            original: root_definitions(schema)
                .into_iter()
                .map(|(id, definition)| (id, definition.clone()))
                .collect(),
        }
    }

    /// Whether the generator still owns root definition `name` unchanged.
    pub(crate) fn owns_root_definition(&self, name: &str) -> bool {
        self.generated_keyword.is_some_and(|keyword| {
            self.names.contains(&DefinitionId {
                keyword: keyword.as_str().to_string(),
                name: name.to_string(),
            })
        })
    }
}

impl DefinitionSnapshot {
    pub(crate) fn retain_unchanged(self, schema: &Value) -> OwnedDefinitions {
        let Self {
            original,
            generated_keyword,
        } = self;
        OwnedDefinitions {
            names: original
                .into_iter()
                .filter_map(|(id, original)| {
                    let current = schema.get(&id.keyword)?.get(&id.name)?;
                    (*current == original).then_some(id)
                })
                .collect(),
            generated_keyword,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DefContainer {
    Defs,
    Definitions,
}

impl DefContainer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Defs => "$defs",
            Self::Definitions => "definitions",
        }
    }

    fn from_keyword(keyword: &str) -> Option<Self> {
        match keyword {
            "$defs" => Some(Self::Defs),
            "definitions" => Some(Self::Definitions),
            _ => None,
        }
    }
}

struct ContainerMap<'a, V> {
    defs: FastRefMap<&'a str, V>,
    definitions: FastRefMap<&'a str, V>,
}

impl<'a, V> ContainerMap<'a, V> {
    fn new() -> Self {
        Self {
            defs: FastRefMap::default(),
            definitions: FastRefMap::default(),
        }
    }

    fn map(&self, container: DefContainer) -> &FastRefMap<&'a str, V> {
        match container {
            DefContainer::Defs => &self.defs,
            DefContainer::Definitions => &self.definitions,
        }
    }

    fn map_mut(&mut self, container: DefContainer) -> &mut FastRefMap<&'a str, V> {
        match container {
            DefContainer::Defs => &mut self.defs,
            DefContainer::Definitions => &mut self.definitions,
        }
    }

    fn len(&self) -> usize {
        self.defs.len() + self.definitions.len()
    }

    fn keys(&self) -> impl Iterator<Item = (DefContainer, &'a str)> + '_ {
        self.defs
            .keys()
            .map(|&name| (DefContainer::Defs, name))
            .chain(
                self.definitions
                    .keys()
                    .map(|&name| (DefContainer::Definitions, name)),
            )
    }
}

struct ContainerSet<'a> {
    defs: FastRefSet<&'a str>,
    definitions: FastRefSet<&'a str>,
}

impl<'a> ContainerSet<'a> {
    fn new() -> Self {
        Self {
            defs: FastRefSet::default(),
            definitions: FastRefSet::default(),
        }
    }

    fn set(&self, container: DefContainer) -> &FastRefSet<&'a str> {
        match container {
            DefContainer::Defs => &self.defs,
            DefContainer::Definitions => &self.definitions,
        }
    }

    fn set_mut(&mut self, container: DefContainer) -> &mut FastRefSet<&'a str> {
        match container {
            DefContainer::Defs => &mut self.defs,
            DefContainer::Definitions => &mut self.definitions,
        }
    }
}

/// Removes only definitions still owned by the generator and unreachable
/// from the final document. Caller-added or caller-modified definitions are
/// never candidates, even when they are dead.
pub(crate) fn prune_unreachable_owned_definitions(
    schema: &mut Value,
    owned: &OwnedDefinitions,
) -> usize {
    if owned.names.is_empty() {
        return 0;
    }
    let all_definitions = root_definitions_borrowed(schema);
    let mut owned_names = ContainerSet::new();
    for id in &owned.names {
        if let Some(container) = DefContainer::from_keyword(&id.keyword) {
            owned_names.set_mut(container).insert(id.name.as_str());
        }
    }
    let mut reachable: FastRefSet<(DefContainer, &str)> =
        FastRefSet::with_capacity_and_hasher(all_definitions.len(), BuildHasherDefault::default());
    let mut pending: VecDeque<(DefContainer, &str)> = VecDeque::new();
    for pair @ (container, name) in all_definitions.keys() {
        if !owned_names.set(container).contains(name) && reachable.insert(pair) {
            pending.push_back(pair);
        }
    }
    let preserve_all = collect_references_outside_root_definitions_borrowed(
        schema,
        &all_definitions,
        &owned_names,
        &mut reachable,
        &mut pending,
    );
    if preserve_all {
        for pair in all_definitions.keys() {
            if reachable.insert(pair) {
                pending.push_back(pair);
            }
        }
    }
    while let Some((container, name)) = pending.pop_front() {
        let Some(&definition) = all_definitions.map(container).get(name) else {
            continue;
        };
        if collect_references_borrowed(
            definition,
            &all_definitions,
            &owned_names,
            &mut reachable,
            &mut pending,
        ) {
            for all_pair in all_definitions.keys() {
                if reachable.insert(all_pair) {
                    pending.push_back(all_pair);
                }
            }
        }
    }

    let removable = owned
        .names
        .iter()
        .filter(|id| {
            DefContainer::from_keyword(&id.keyword)
                .is_none_or(|container| !reachable.contains(&(container, id.name.as_str())))
        })
        .cloned()
        .collect::<Vec<_>>();
    for id in &removable {
        if let Some(definitions) = schema.get_mut(&id.keyword).and_then(Value::as_object_mut) {
            definitions.remove(&id.name);
        }
    }
    for container in [DefContainer::Defs, DefContainer::Definitions] {
        let keyword = container.as_str();
        let remove_empty = schema
            .get(keyword)
            .and_then(Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
            && removable.iter().any(|id| id.keyword == keyword);
        if remove_empty && let Some(object) = schema.as_object_mut() {
            object.remove(keyword);
        }
    }
    removable.len()
}

fn root_definitions_borrowed(schema: &Value) -> ContainerMap<'_, &Value> {
    let mut out = ContainerMap::new();
    for container in [DefContainer::Defs, DefContainer::Definitions] {
        let Some(definitions) = schema.get(container.as_str()).and_then(Value::as_object) else {
            continue;
        };
        let target = out.map_mut(container);
        target.reserve(definitions.len());
        for (name, definition) in definitions {
            target.insert(name.as_str(), definition);
        }
    }
    out
}

fn root_definitions(schema: &Value) -> BTreeMap<DefinitionId, &Value> {
    let mut out = BTreeMap::new();
    for keyword in ["$defs", "definitions"] {
        let Some(definitions) = schema.get(keyword).and_then(Value::as_object) else {
            continue;
        };
        for (name, definition) in definitions {
            out.insert(
                DefinitionId {
                    keyword: keyword.to_string(),
                    name: name.clone(),
                },
                definition,
            );
        }
    }
    out
}

fn collect_references_outside_root_definitions_borrowed<'a>(
    schema: &'a Value,
    all_definitions: &ContainerMap<'a, &'a Value>,
    owned_names: &ContainerSet<'a>,
    reachable: &mut FastRefSet<(DefContainer, &'a str)>,
    pending: &mut VecDeque<(DefContainer, &'a str)>,
) -> bool {
    let Some(root) = schema.as_object() else {
        return collect_references_borrowed(
            schema,
            all_definitions,
            owned_names,
            reachable,
            pending,
        );
    };
    let mut preserve_all = false;
    for (key, child) in root {
        if key == "$defs" || key == "definitions" {
            continue;
        }
        if key == "$ref"
            && let Value::String(reference) = child
        {
            preserve_all |= record_reference_borrowed(
                reference,
                all_definitions,
                owned_names,
                reachable,
                pending,
            );
        } else if matches!(child, Value::Object(_) | Value::Array(_)) {
            preserve_all |= collect_references_borrowed(
                child,
                all_definitions,
                owned_names,
                reachable,
                pending,
            );
        }
    }
    preserve_all
}

fn collect_references_borrowed<'a>(
    schema: &'a Value,
    all_definitions: &ContainerMap<'a, &'a Value>,
    owned_names: &ContainerSet<'a>,
    reachable: &mut FastRefSet<(DefContainer, &'a str)>,
    pending: &mut VecDeque<(DefContainer, &'a str)>,
) -> bool {
    match schema {
        Value::Object(object) => {
            if object.len() == 1
                && let Some((key, child)) = object.iter().next()
            {
                if key == "$ref"
                    && let Value::String(reference) = child
                {
                    return record_reference_borrowed(
                        reference,
                        all_definitions,
                        owned_names,
                        reachable,
                        pending,
                    );
                }
                if matches!(child, Value::Object(_) | Value::Array(_)) {
                    return collect_references_borrowed(
                        child,
                        all_definitions,
                        owned_names,
                        reachable,
                        pending,
                    );
                }
                return false;
            }
            let mut preserve_all = false;
            for (key, child) in object {
                if key == "$ref"
                    && let Value::String(reference) = child
                {
                    preserve_all |= record_reference_borrowed(
                        reference,
                        all_definitions,
                        owned_names,
                        reachable,
                        pending,
                    );
                } else if matches!(child, Value::Object(_) | Value::Array(_)) {
                    preserve_all |= collect_references_borrowed(
                        child,
                        all_definitions,
                        owned_names,
                        reachable,
                        pending,
                    );
                }
            }
            preserve_all
        }
        Value::Array(items) => {
            let mut preserve_all = false;
            for item in items {
                if matches!(item, Value::Object(_) | Value::Array(_)) {
                    preserve_all |= collect_references_borrowed(
                        item,
                        all_definitions,
                        owned_names,
                        reachable,
                        pending,
                    );
                }
            }
            preserve_all
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}

fn record_reference_borrowed<'a>(
    reference: &str,
    all_definitions: &ContainerMap<'a, &'a Value>,
    owned_names: &ContainerSet<'a>,
    reachable: &mut FastRefSet<(DefContainer, &'a str)>,
    pending: &mut VecDeque<(DefContainer, &'a str)>,
) -> bool {
    match definition_pair_from_reference(reference) {
        Ok(Some((container, name))) => {
            let resolved = all_definitions
                .map(container)
                .get_key_value(name.as_ref())
                .map(|(&stored, _)| stored)
                .or_else(|| owned_names.set(container).get(name.as_ref()).copied());
            if let Some(stored) = resolved
                && reachable.insert((container, stored))
            {
                pending.push_back((container, stored));
            }
            false
        }
        Ok(None) => false,
        Err(()) => true,
    }
}

fn definition_pair_from_reference(
    reference: &str,
) -> Result<Option<(DefContainer, Cow<'_, str>)>, ()> {
    if let Some(DefinitionReferenceParts {
        keyword,
        name,
        suffix: _,
    }) = parse_definition_reference_parts(reference)
    {
        let container = match keyword {
            DefinitionsKeyword::Defs => DefContainer::Defs,
            DefinitionsKeyword::Definitions => DefContainer::Definitions,
        };
        return Ok(Some((container, name)));
    }
    let Some(fragment) = helm_schema_json_schema_walk::local_reference_fragment(reference) else {
        // A same-document reference that is no valid URI reference may
        // address any definition.
        return if reference.starts_with('#') {
            Err(())
        } else {
            Ok(None)
        };
    };
    if !fragment.starts_with('/') {
        return Ok(None);
    }
    let decoded_segments = fragment
        .split('/')
        .map(helm_schema_json_schema_walk::unescape_json_pointer_segment)
        .collect::<Vec<_>>();
    let [root, keyword, name, ..] = decoded_segments.as_slice() else {
        return Ok(None);
    };
    if root.is_empty()
        && let Some(container) = DefContainer::from_keyword(keyword)
    {
        return Ok(Some((container, Cow::Owned(name.clone()))));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "tests/reachability.rs"]
mod tests;
