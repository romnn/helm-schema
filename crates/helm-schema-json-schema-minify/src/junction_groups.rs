use std::borrow::Cow;
use std::collections::{BTreeSet, hash_map};

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{
    DefinitionReference, DefinitionReferenceParts, DefinitionsKeyword, GENERATED_DEFINITIONS,
    ReferenceSiblings, parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Value, json};

use crate::{
    FastStrMap, has_reference_scope, is_pure_ref_object, protected_reference_targets_with_scope,
    value_address,
};

#[cfg(test)]
#[path = "tests/junction_groups.rs"]
mod tests;

const MIN_GROUPED_REFERENCES: usize = 8;

fn draft_07(schema: &Value) -> bool {
    matches!(
        schema.get("$schema").and_then(Value::as_str),
        Some(
            "http://json-schema.org/draft-07/schema#" | "https://json-schema.org/draft-07/schema#"
        )
    )
}

#[cfg(test)]
pub(crate) fn flatten_junctions(schema: &mut Value) {
    flatten_junctions_with_scope(schema, true);
}

#[tracing::instrument(skip_all)]
pub(crate) fn flatten_junctions_with_scope(schema: &mut Value, has_scoped: bool) {
    if !draft_07(schema) {
        return;
    }
    let Some(protected) = protected_reference_targets_with_scope(schema, has_scoped) else {
        return;
    };
    let container = GENERATED_DEFINITIONS.as_str();
    let Some(definitions) = schema.get(container).and_then(Value::as_object) else {
        return;
    };
    let mut candidates = definitions
        .iter()
        .filter(|(_, body)| !protected.contains(&value_address(body)))
        .filter_map(|(name, body)| Some((name.clone(), (junction_keyword(body)?, 0))))
        .collect::<FastStrMap<_, _>>();
    count_definition_uses(schema, &mut candidates);
    let mut selected = BTreeSet::new();
    find_splices(schema, &protected, &candidates, has_scoped, &mut selected);

    // Keep map entries until the splices finish so other protected positions retain their addresses.
    let mut removed = FastStrMap::default();
    if let Some(definitions) = schema.get_mut(container).and_then(Value::as_object_mut) {
        for (name, body) in definitions {
            if selected.contains(name) {
                removed.insert(name.clone(), std::mem::take(body));
            }
        }
    }
    splice_junctions(schema, &protected, has_scoped, &mut removed);
    if let Some(definitions) = schema.get_mut(container).and_then(Value::as_object_mut) {
        for name in selected {
            if let Some(body) = removed.remove(&name) {
                definitions.insert(name, body);
            } else {
                definitions.remove(&name);
            }
        }
    }
}

fn junction_keyword(node: &Value) -> Option<&'static str> {
    if node.as_object()?.len() != 1 {
        return None;
    }
    ["allOf", "anyOf"]
        .into_iter()
        .find(|keyword| node.get(keyword).is_some_and(Value::is_array))
}

fn whole_definition_reference(node: &Value) -> Option<Cow<'_, str>> {
    let DefinitionReferenceParts {
        keyword,
        name,
        suffix,
    } = parse_definition_reference_parts(node.get("$ref")?.as_str()?)?;
    (keyword == GENERATED_DEFINITIONS && suffix.is_empty()).then_some(name)
}

fn count_definition_uses(node: &Value, candidates: &mut FastStrMap<String, (&'static str, usize)>) {
    if let Some(object) = node.as_object()
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
        && key == "$ref"
    {
        if let Some(reference) = val.as_str()
            && let Some(DefinitionReferenceParts {
                keyword,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            && keyword == GENERATED_DEFINITIONS
            && suffix.is_empty()
            && let Some((_, count)) = candidates.get_mut(name.as_ref())
        {
            *count += 1;
        }
        return;
    }
    if let Some(name) = whole_definition_reference(node)
        && let Some((_, count)) = candidates.get_mut(name.as_ref())
    {
        *count += 1;
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        count_definition_uses(child, candidates);
    });
}

fn find_splices(
    node: &Value,
    protected: &AHashSet<usize>,
    candidates: &FastStrMap<String, (&'static str, usize)>,
    has_scoped: bool,
    selected: &mut BTreeSet<String>,
) {
    if is_pure_ref_object(node) {
        return;
    }
    for keyword in ["allOf", "anyOf"] {
        if let Some(array) = node.get(keyword)
            && !protected.contains(&value_address(array))
            && let Some(items) = array.as_array()
        {
            for item in items {
                if item.as_object().is_some_and(|object| object.len() == 1)
                    && let Some(name) = whole_definition_reference(item)
                    && candidates.get(name.as_ref()) == Some(&(keyword, 1))
                {
                    selected.insert(name.into_owned());
                }
            }
        }
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            find_splices(child, protected, candidates, has_scoped, selected);
        }
    });
}

fn splice_junctions(
    node: &mut Value,
    protected: &AHashSet<usize>,
    has_scoped: bool,
    removed: &mut FastStrMap<String, Value>,
) {
    if is_pure_ref_object(node) {
        return;
    }
    for keyword in ["allOf", "anyOf"] {
        if let Some(array) = node.get_mut(keyword)
            && !protected.contains(&value_address(array))
            && let Some(items) = array.as_array_mut()
        {
            let mut pending = std::mem::take(items);
            pending.reverse();
            while let Some(mut arm) = pending.pop() {
                if arm.as_object().is_some_and(|object| object.len() == 1) {
                    if let Some(name) = whole_definition_reference(&arm)
                        && let Some(body) = removed.remove(name.as_ref())
                    {
                        arm = body;
                    }
                    if let Some(children) = arm.get_mut(keyword).and_then(Value::as_array_mut) {
                        pending.extend(std::mem::take(children).into_iter().rev());
                        continue;
                    }
                }
                items.push(arm);
            }
        }
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            splice_junctions(child, protected, has_scoped, removed);
        }
    });
}

#[cfg(test)]
pub(crate) fn share_reference_groups(schema: &mut Value) {
    share_groups_with_mode(schema, MIN_GROUPED_REFERENCES, false, true);
}

#[tracing::instrument(skip_all)]
pub(crate) fn share_reference_groups_with_scope(schema: &mut Value, has_scoped: bool) {
    share_groups_with_mode(schema, MIN_GROUPED_REFERENCES, false, has_scoped);
}

#[allow(
    dead_code,
    reason = "entry point retained for tests and non-plain callers"
)]
pub(crate) fn share_groups(schema: &mut Value, minimum: usize) -> Vec<String> {
    share_groups_with_mode(schema, minimum, false, true)
}

pub(crate) fn share_groups_with_mode(
    schema: &mut Value,
    minimum: usize,
    plain_refs_only: bool,
    has_scoped: bool,
) -> Vec<String> {
    if !draft_07(schema) {
        return Vec::new();
    }
    let keyword = GENERATED_DEFINITIONS.as_str();
    let Some(definitions) = schema.get(keyword).and_then(Value::as_object) else {
        return Vec::new();
    };
    let prefix = GENERATED_DEFINITIONS.reference("");
    let mut demand = FastStrMap::<String, usize>::default();
    visit_junctions(schema, minimum, has_scoped, &mut |_, _, items| {
        for reference in items
            .iter()
            .filter_map(|item| pure_reference(item, &prefix))
        {
            if let Some(count) = demand.get_mut(reference) {
                *count += 1;
            } else {
                demand.insert(reference.to_owned(), 1);
            }
        }
    });
    if !demand.values().any(|count| *count > 1) {
        return Vec::new();
    }
    let protected = if plain_refs_only {
        None
    } else {
        let Some(protected) = protected_reference_targets_with_scope(schema, has_scoped) else {
            return Vec::new();
        };
        Some(protected)
    };
    let mut demand = demand.into_iter().collect::<Vec<_>>();
    // Adjacent ranks put the most widely reused operands in the same intervals.
    demand.sort_unstable_by(|(left, left_uses), (right, right_uses)| {
        right_uses.cmp(left_uses).then_with(|| left.cmp(right))
    });
    let references = demand
        .into_iter()
        .map(|(reference, _)| reference)
        .collect::<Vec<_>>();
    let ranks = references
        .iter()
        .enumerate()
        .map(|(rank, reference)| (reference.as_str(), rank))
        .collect::<FastStrMap<_, _>>();
    let mut groups = ReferenceGroups::default();
    let mut roots = AHashMap::new();
    visit_junctions(schema, minimum, has_scoped, &mut |node, keyword, items| {
        let address = value_address(node);
        if protected.as_ref().is_some_and(|set| set.contains(&address)) {
            return;
        }
        let mut operands = items
            .iter()
            .filter_map(|item| ranks.get(pure_reference(item, &prefix)?).copied())
            .collect::<Vec<_>>();
        if operands.len() < minimum {
            return;
        }
        operands.sort_unstable();
        operands.dedup();
        if let Some(root) = groups.balance(keyword, &operands) {
            roots.insert(address, (keyword, root));
        }
    });
    let reserved = definitions
        .keys()
        .map(String::as_str)
        .collect::<AHashSet<_>>();
    let names = groups.profitable_names(
        roots.values().map(|&(_, root)| root),
        &references,
        &reserved,
    );
    if names.iter().all(Option::is_none) {
        return Vec::new();
    }

    groups.rewrite_junctions(schema, &roots, &references, &names, &prefix, has_scoped);
    let Some(definitions) = schema.get_mut(keyword).and_then(Value::as_object_mut) else {
        return Vec::new();
    };
    for (group, name) in groups.groups.iter().zip(&names) {
        let Some(name) = name else {
            continue;
        };
        let &Group { keyword, children } = group;
        let mut items = Vec::new();
        for child in children {
            groups.append(child, &references, &names, &mut items);
        }
        definitions.insert(name.clone(), json!({(keyword): items}));
    }
    names.into_iter().flatten().collect()
}

fn visit_junctions(
    node: &Value,
    minimum: usize,
    has_scoped: bool,
    visit: &mut impl FnMut(&Value, &'static str, &[Value]),
) {
    if is_pure_ref_object(node) {
        return;
    }
    if let Some(keyword) = junction_keyword(node)
        && let Some(items) = node.get(keyword).and_then(Value::as_array)
        && items.len() >= minimum
    {
        visit(node, keyword, items);
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            visit_junctions(child, minimum, has_scoped, visit);
        }
    });
}

fn pure_reference<'a>(value: &'a Value, prefix: &str) -> Option<&'a str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    value
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|reference| reference.starts_with(prefix))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Operand {
    Reference(usize),
    Group(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Group {
    keyword: &'static str,
    children: [Operand; 2],
}

#[derive(Default)]
struct ReferenceGroups {
    groups: Vec<Group>,
    interned: AHashMap<Group, usize>,
}

impl ReferenceGroups {
    fn balance(&mut self, keyword: &'static str, ranks: &[usize]) -> Option<Operand> {
        let (first, last) = (*ranks.first()?, *ranks.last()?);
        if first == last {
            return Some(Operand::Reference(first));
        }
        // The highest differing bit fixes the same split for a subset in any junction.
        let bit = 1 << (usize::BITS - 1 - (first ^ last).leading_zeros());
        let pivot = last & !(bit - 1);
        let (left, right) = ranks.split_at(ranks.partition_point(|rank| *rank < pivot));
        let children = [self.balance(keyword, left)?, self.balance(keyword, right)?];
        let group = Group { keyword, children };
        let id = match self.interned.entry(group) {
            hash_map::Entry::Occupied(entry) => *entry.get(),
            hash_map::Entry::Vacant(entry) => {
                let id = self.groups.len();
                entry.insert(id);
                self.groups.push(group);
                id
            }
        };
        Some(Operand::Group(id))
    }

    fn profitable_names(
        &self,
        roots: impl Iterator<Item = Operand>,
        references: &[String],
        reserved: &AHashSet<&str>,
    ) -> Vec<Option<String>> {
        let costs = self.expanded_costs(references);
        let mut uses = vec![0; self.groups.len()];
        for root in roots {
            add_use(&mut uses, root, 1);
        }
        let mut names = vec![None; self.groups.len()];
        let short_width = (reserved.len() + self.groups.len()).max(1).ilog(62) + 1;
        let short_name = "x".repeat(usize::try_from(short_width).unwrap_or_default());
        let mut available = (0..)
            .map(|ordinal| format!("constrains/group-{ordinal}"))
            .filter(|name| !reserved.contains(name.as_str()))
            .peekable();

        // Parents have larger IDs than their children. An emitted parent carries just
        // one copy of its children, regardless of how many times it is referenced.
        for (id, (&Group { keyword, children }, slot)) in
            self.groups.iter().zip(&mut names).enumerate().rev()
        {
            let Some((&count, cost)) = uses.get(id).zip(costs.get(id)) else {
                continue;
            };
            if count > 1
                && let Some(name) = available.peek()
                && cost.saves_bytes(count, keyword, name, &short_name)
            {
                *slot = available.next();
            }
            for child in children {
                add_use(&mut uses, child, if slot.is_some() { 1 } else { count });
            }
        }
        names
    }

    fn expanded_costs(&self, references: &[String]) -> Vec<ArrayCost> {
        let references = references
            .iter()
            .map(|reference| ArrayCost::reference(reference))
            .collect::<Vec<_>>();
        let mut expanded = Vec::with_capacity(self.groups.len());
        for &Group {
            keyword: _,
            children,
        } in &self.groups
        {
            let [left, right] = children.map(|operand| {
                match operand {
                    Operand::Reference(rank) => references.get(rank),
                    Operand::Group(id) => expanded.get(id),
                }
                .copied()
                .unwrap_or_default()
            });
            expanded.push(ArrayCost {
                readable: left.readable + right.readable,
                shortened: left.shortened + right.shortened,
            });
        }
        expanded
    }

    fn rewrite_junctions(
        &self,
        node: &mut Value,
        roots: &AHashMap<usize, (&'static str, Operand)>,
        references: &[String],
        names: &[Option<String>],
        prefix: &str,
        has_scoped: bool,
    ) {
        if is_pure_ref_object(node) {
            return;
        }
        let address = value_address(node);
        // Descendant positions must be processed before a parent moves its arms.
        visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
            if !has_scoped || !has_reference_scope(child) {
                self.rewrite_junctions(child, roots, references, names, prefix, has_scoped);
            }
        });
        let Some(&(keyword, root)) = roots.get(&address) else {
            return;
        };
        let Some(items) = node.get_mut(keyword).and_then(Value::as_array_mut) else {
            return;
        };
        let mut replacements = Vec::new();
        self.append(root, references, names, &mut replacements);
        if replacements.len()
            < items
                .iter()
                .filter_map(|item| pure_reference(item, prefix))
                .count()
        {
            items.retain(|item| pure_reference(item, prefix).is_none());
            items.extend(replacements);
        }
    }

    fn append(
        &self,
        operand: Operand,
        references: &[String],
        names: &[Option<String>],
        items: &mut Vec<Value>,
    ) {
        match operand {
            Operand::Reference(rank) => {
                if let Some(reference) = references.get(rank) {
                    items.push(json!({"$ref": reference}));
                }
            }
            Operand::Group(id) => {
                if let Some(Some(name)) = names.get(id) {
                    items.push(json!({"$ref": GENERATED_DEFINITIONS.reference(name)}));
                } else if let Some(group) = self.groups.get(id) {
                    for child in group.children {
                        self.append(child, references, names, items);
                    }
                }
            }
        }
    }
}

fn add_use(uses: &mut [usize], operand: Operand, count: usize) {
    if let Operand::Group(id) = operand
        && let Some(uses) = uses.get_mut(id)
    {
        *uses += count;
    }
}

#[derive(Clone, Copy, Default)]
struct ArrayCost {
    readable: usize,
    shortened: usize,
}

impl ArrayCost {
    fn reference(reference: &str) -> Self {
        let readable = reference_item_bytes(reference);
        // Price the removed operand at its shortest spelling and the new group at
        // the widest available short key. Using the existing keys and appending
        // the new group would fit, even before ranking keys again by reference count.
        let shortened = parse_definition_reference_parts(reference).map_or(readable, |parsed| {
            let short_bytes = if parsed.suffix.is_empty() {
                match parsed.keyword {
                    DefinitionsKeyword::Definitions => reference_item_bytes("#/definitions/x"),
                    DefinitionsKeyword::Defs => reference_item_bytes("#/$defs/x"),
                }
            } else {
                let short_ref = DefinitionReference {
                    keyword: parsed.keyword,
                    name: "x".to_owned(),
                    suffix: parsed.suffix.into_owned(),
                }
                .to_reference();
                reference_item_bytes(&short_ref)
            };
            short_bytes.min(readable)
        });
        Self {
            readable,
            shortened,
        }
    }

    fn saves_bytes(self, uses: usize, keyword: &str, name: &str, short_name: &str) -> bool {
        let keyword_len = json_string_len(keyword);
        let saves = |expanded: usize, name: &str| {
            let reference = reference_item_bytes(&GENERATED_DEFINITIONS.reference(name));
            // Strip the outer braces. The definition separator pays for the final
            // operand separator already included in `expanded`.
            // Equivalent to `json!({(name): {(keyword): []}}).to_string().len() - 2`.
            let definition = json_string_len(name) + keyword_len + 6;
            (uses - 1) * expanded > uses * reference + definition
        };
        saves(self.readable, name) && saves(self.shortened, short_name)
    }
}

/// Exact UTF-8 byte length of `serde_json::to_string(s)`.
#[inline]
fn json_string_len(s: &str) -> usize {
    let mut len = 2 + s.len();
    for &byte in s.as_bytes() {
        match byte {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => len += 1,
            0x00..=0x1f => len += 5,
            _ => {}
        }
    }
    len
}

/// Exact byte length of `json!({"$ref": reference}).to_string().len() + 1`.
#[inline]
fn reference_item_bytes(reference: &str) -> usize {
    10 + json_string_len(reference)
}
