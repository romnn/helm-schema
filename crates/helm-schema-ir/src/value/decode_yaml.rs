//! Structured YAML decoding of multi-part captured text buffers (`fromYaml` / `fromYamlArray`).
//!
//! Reuses [`super::yaml::OutputPlacement`] to parse a captured [`super::TextBuffer`] into bounded
//! YAML layouts, guarding each decoded value by the layout's exact uniqueness, validity, and
//! lexical-preservation predicates so any unpreserved or ambiguous input widens cleanly to the
//! decoder's unknown fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{Guard, GuardValue, Predicate, ValuePattern, ValuesPath};
use helm_schema_syntax::{
    HelmYamlDocument, HelmYamlKeyKind, HelmYamlMappingKey, ScalarStyle, YamlNodeKind,
    helm_yaml_document, helm_yaml_mapping_key,
};

use super::operations::{
    MapFields, decode, decode_literal, decoded_error_map, decoded_error_sequence, decoded_null_map,
    deserialize_fallback, deserialize_yaml_node, fresh_map,
};
use super::relationship::{Decoder, ValueOperation};
use super::scalar_value::ScalarContent;
use super::text::{TextTerm, quote_nil_condition};
use super::work::WorkBudget;
use super::yaml::{DecodeLayout, NodeIx, OutputPlacement, PayloadShape, Piece, PlacedDocument};
use super::{
    Coverage, Datum, Field, FrozenTest, FrozenValue, Leaf, ObjectData, OutputNode, Remainder,
    ScalarType, State, TextBuffer, TextPart, TypeCoverage, UnknownValue, Value, ValueNode,
};
use crate::losses::lost;

/// Placement work budget for decoding one captured YAML buffer.
const DECODE_PLACEMENT_BUDGET: usize = 256;
/// Maximum top-level parts in a captured YAML buffer eligible for structured decoding.
const MAX_DECODE_PARTS: usize = 64;
/// Maximum number of layouts decoded from one captured YAML buffer.
const MAX_DECODE_LAYOUTS: usize = 4;
/// Maximum YAML AST nodes visited while decoding one layout.
const MAX_DECODE_NODES: usize = 128;
/// Maximum distinct `ValuesPath`s in a decoded layout's outer guard before widening.
const MAX_DECODE_GUARD_PATHS: usize = 8;
/// Maximum sequence items decoded in one YAML sequence node.
const MAX_DECODE_SEQUENCE_ITEMS: usize = 128;
/// Maximum AST nesting depth while decoding a YAML layout.
const MAX_DECODE_DEPTH: usize = 12;

/// Decodes a multi-part `TextBuffer` for `fromYaml` or `fromYamlArray`, falling back to
/// `unknown_decoded` wherever the YAML layout is invalid, ambiguous, or lexically unpreserved.
pub(super) fn decode_yaml_capture(
    decoder: Decoder,
    function: &str,
    graph: &Rc<TextBuffer>,
    frozen: &FrozenValue,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
) -> Value {
    let fallback =
        |state: &mut State| deserialize_fallback(decoder, function, frozen, influences, state);
    if !matches!(decoder, Decoder::YamlMap | Decoder::YamlSequence)
        || depth > 8
        || graph.parts.len() > MAX_DECODE_PARTS
    {
        return fallback(state);
    }
    let ambient = state.feasible_path_predicate();
    let mut remaining = DECODE_PLACEMENT_BUDGET;
    let placement = OutputPlacement::for_decode(graph, &ambient, state, &mut remaining);
    let layouts = placement.decode_layouts();
    if layouts.is_empty() || layouts.len() > MAX_DECODE_LAYOUTS {
        return fallback(state);
    }
    let unknown = placement.unknown_predicate().clone();
    let effective_guards: Vec<Option<Predicate>> = layouts
        .iter()
        .map(|layout| {
            let doc_guard = if layout.source_mapped {
                match layout.documents.as_slice() {
                    [doc] => doc.completion_guard(),
                    _ => Predicate::True,
                }
            } else {
                Predicate::True
            };
            let guard = state
                .heap
                .arena
                .predicate_memo
                .normalize(Predicate::all(vec![
                    layout.condition.clone(),
                    layout.invalid.negated(),
                    layout.local_unknown.negated(),
                    doc_guard,
                ]));
            (!guard.contains_approximation()).then_some(guard)
        })
        .collect();
    let layout_conditions: Vec<&Predicate> =
        layouts.iter().map(|layout| layout.condition).collect();
    let runner = LayoutDecoder {
        decoder,
        function,
        source: frozen,
        effective_guards: &effective_guards,
        layout_conditions: &layout_conditions,
        unknown: &unknown,
        influences,
    };
    let mut arms = Vec::new();
    for (index, layout) in layouts.iter().enumerate() {
        let Some((guard, parsed)) = runner.decode_layout(layout, index, state, depth) else {
            continue;
        };
        let value = if decoder == Decoder::YamlMap {
            let sealed = state.heap.arena.snapshot();
            attach_capture_derivation(parsed, frozen, decoder, sealed, 0)
        } else {
            parsed
        };
        if guard == Predicate::True {
            return value;
        }
        arms.push((guard, value));
    }
    if arms.is_empty() {
        return fallback(state);
    }
    let mut result = fallback(state);
    for (guard, value) in arms.into_iter().rev() {
        let decision = state
            .heap
            .arena
            .decision(guard.clone(), guard.negated(), Coverage::Exact);
        result = Value::select(decision, value, result);
    }
    result
}

fn attach_capture_derivation(
    value: Value,
    frozen: &FrozenValue,
    decoder: Decoder,
    sealed: super::SnapshotId,
    depth: usize,
) -> Value {
    if depth >= 8 {
        return value;
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            attach_capture_derivation(yes.clone(), frozen, decoder, sealed, depth + 1),
            attach_capture_derivation(no.clone(), frozen, decoder, sealed, depth + 1),
        ),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(_),
                },
            origin: _,
        }) => value.derived(
            frozen.clone(),
            ValueOperation::DecodeCapture { decoder, sealed },
        ),
        ValueNode::Leaf(_) => value,
    }
}

struct LayoutDecoder<'a> {
    decoder: Decoder,
    function: &'a str,
    source: &'a FrozenValue,
    effective_guards: &'a [Option<Predicate>],
    layout_conditions: &'a [&'a Predicate],
    unknown: &'a Predicate,
    influences: &'a BTreeSet<ValuesPath>,
}

impl<'a> LayoutDecoder<'a> {
    fn decode_layout(
        &self,
        layout: &DecodeLayout<'a>,
        index: usize,
        state: &mut State,
        depth: usize,
    ) -> Option<(Predicate, Value)> {
        if !layout.source_mapped || layout.documents.len() != 1 {
            return None;
        }
        let document = layout.documents.first()?;
        let effective = self.effective_guards.get(index)?.as_ref()?;
        let mut parts = vec![effective.clone(), self.unknown.negated()];
        for (other_index, other_condition) in self.layout_conditions.iter().enumerate() {
            if other_index != index {
                parts.push((*other_condition).negated());
            }
        }
        let base_guard = state
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::all(parts));
        if base_guard == Predicate::False
            || base_guard.contains_approximation()
            || (base_guard != Predicate::True
                && base_guard.value_paths().len() > MAX_DECODE_GUARD_PATHS)
        {
            return None;
        }
        let mut ctx = DecodeCtx {
            document,
            origin: DecodedOrigin {
                decoder: self.decoder,
                source: self.source,
            },
            influences: self.influences,
            extra_guards: Vec::new(),
            budget: WorkBudget::new(MAX_DECODE_NODES),
        };
        let decoded = ctx.decode_root(self.decoder, self.function, state, depth)?;
        let guard = if ctx.extra_guards.is_empty() {
            base_guard
        } else {
            let mut all = vec![base_guard];
            all.extend(ctx.extra_guards);
            let guard = state
                .heap
                .arena
                .predicate_memo
                .normalize(Predicate::all(all));
            if guard == Predicate::False
                || guard.contains_approximation()
                || (guard != Predicate::True && guard.value_paths().len() > MAX_DECODE_GUARD_PATHS)
            {
                return None;
            }
            guard
        };
        Some((guard, decoded))
    }
}

#[derive(Clone, Copy)]
struct DecodedOrigin<'a> {
    decoder: Decoder,
    source: &'a FrozenValue,
}

impl DecodedOrigin<'_> {
    fn tag(&self, value: Value) -> Value {
        value.derived_with_inputs(
            self.source.clone(),
            ValueOperation::DecodedMember(self.decoder),
            BTreeSet::new(),
        )
    }

    /// An unknown YAML scalar decoded from a `ScalarStyle::Plain` AST node (`nil`, `bool`,
    /// `float64`, or `string` in `sigs.k8s.io/yaml`, never a mutable map or slice).
    fn unknown_scalar(&self, state: &mut State, inputs: BTreeSet<ValuesPath>) -> Value {
        let opaque = || {
            state
                .heap
                .arena
                .decision(Predicate::False, Predicate::False, Coverage::Partial)
        };
        let nil_val = Value::nil().with_influences(inputs.clone(), lost!(flat Decode));
        let bool_val = Value::scalar(ScalarType::Bool, None)
            .with_influences(inputs.clone(), lost!(flat Decode));
        let num_val = Value::scalar(ScalarType::Float64, None)
            .with_influences(inputs.clone(), lost!(flat Decode));
        let str_val = self.generic_string(inputs);
        Value::select(
            opaque(),
            Value::select(opaque(), nil_val, bool_val),
            Value::select(opaque(), num_val, str_val),
        )
    }

    fn generic_string(&self, inputs: BTreeSet<ValuesPath>) -> Value {
        self.tag(
            Value::scalar(ScalarType::String, None).with_influences(inputs, lost!(flat Decode)),
        )
    }
}

struct DecodeCtx<'a> {
    document: &'a PlacedDocument<'a>,
    origin: DecodedOrigin<'a>,
    influences: &'a BTreeSet<ValuesPath>,
    extra_guards: Vec<Predicate>,
    budget: WorkBudget,
}

impl<'a> DecodeCtx<'a> {
    fn selection_guard(&self, node: NodeIx, state: &State) -> Predicate {
        state
            .heap
            .arena
            .predicate_memo
            .normalize(self.document.selection_guard(node))
    }

    fn term_selection_guard(&self, term: &super::yaml::PlacedTerm<'a>, state: &State) -> Predicate {
        state
            .heap
            .arena
            .predicate_memo
            .normalize(self.document.term_selection_guard(term))
    }

    fn single_root(&self) -> Result<Option<NodeIx>, ()> {
        let mut roots = self.document.roots().filter(|node| {
            !matches!(
                self.document.kind(*node),
                Some(YamlNodeKind::Comment | YamlNodeKind::DocumentEnd)
            )
        });
        let Some(mut root) = roots.next() else {
            return Ok(None);
        };
        if roots.next().is_some() {
            return Err(());
        }
        if self.document.kind(root) == Some(YamlNodeKind::Document) {
            let mut children = self.document.children(root).iter().copied().filter(|node| {
                !matches!(
                    self.document.kind(*node),
                    Some(YamlNodeKind::Comment | YamlNodeKind::DocumentEnd)
                )
            });
            let Some(child) = children.next() else {
                return Ok(None);
            };
            if children.next().is_some() {
                return Err(());
            }
            root = child;
        }
        Ok(Some(root))
    }

    fn decode_root(
        &mut self,
        decoder: Decoder,
        function: &str,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        let empty_root = |state: &mut State| match decoder {
            Decoder::YamlMap => Some(decoded_null_map(decoder, state)),
            Decoder::YamlSequence => Some(Value::sequence(Vec::new())),
            Decoder::JsonMap | Decoder::JsonSequence | Decoder::JsonValue => None,
        };
        let has_trailing = self.document.has_trailing_content();
        let Some(root) = self.single_root().ok()? else {
            if has_trailing && self.document.has_local_uncertainty() {
                return None;
            }
            return empty_root(state);
        };
        if let Some(placement) = self.document.serialization(root) {
            let sel = self.term_selection_guard(&placement.term, state);
            if sel.contains_approximation() || (has_trailing && sel != Predicate::True) {
                return None;
            }
            if sel == Predicate::False {
                return empty_root(state);
            }
            let value =
                self.decode_serialized_root(decoder, function, &placement.term, state, depth)?;
            if sel == Predicate::True {
                return Some(value);
            }
            let empty = empty_root(state)?;
            let decision = state
                .heap
                .arena
                .decision(sel.clone(), sel.negated(), Coverage::Exact);
            return Some(Value::select(decision, value, empty));
        }
        match (decoder, self.document.kind(root)?) {
            (Decoder::YamlMap, YamlNodeKind::Mapping | YamlNodeKind::FlowMapping) => {
                self.decode_mapping(root, true, state, depth)
            }
            (Decoder::YamlSequence, YamlNodeKind::Sequence | YamlNodeKind::FlowSequence) => {
                self.decode_sequence(root, true, state, depth)
            }
            (Decoder::YamlMap, YamlNodeKind::Sequence | YamlNodeKind::FlowSequence) => {
                (self.selection_guard(root, state) == Predicate::True)
                    .then(|| decoded_error_map(state))
            }
            (Decoder::YamlSequence, YamlNodeKind::Mapping | YamlNodeKind::FlowMapping) => {
                (self.selection_guard(root, state) == Predicate::True)
                    .then(|| decoded_error_sequence(state))
            }
            _ if !self.document.has_hole(root) => {
                let sel = self.selection_guard(root, state);
                if sel.contains_approximation() || (has_trailing && sel != Predicate::True) {
                    return None;
                }
                if sel == Predicate::False {
                    return empty_root(state);
                }
                let text = self.document.node_text(root)?;
                let value = decode_literal(decoder, text, state)?;
                if sel == Predicate::True {
                    return Some(value);
                }
                let empty = empty_root(state)?;
                let decision =
                    state
                        .heap
                        .arena
                        .decision(sel.clone(), sel.negated(), Coverage::Exact);
                Some(Value::select(decision, value, empty))
            }
            _ => None,
        }
    }

    fn decode_serialized_root(
        &mut self,
        decoder: Decoder,
        function: &str,
        term: &super::yaml::PlacedTerm<'a>,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        let node = term.emitted_node()?;
        self.decode_output_node(
            node,
            OutputDecodeMode::SerializedRoot {
                decoder,
                function,
                yaml_depth: depth,
            },
            state,
            0,
        )
    }

    fn decode_node(&mut self, node: NodeIx, state: &mut State, depth: usize) -> Option<Value> {
        if depth >= MAX_DECODE_DEPTH || !self.budget.charge(1) {
            return None;
        }
        if let Some(placement) = self.document.serialization(node) {
            return self.decode_serialized_value(&placement.term, state, depth);
        }
        let kind = self.document.kind(node)?;
        match kind {
            YamlNodeKind::Mapping | YamlNodeKind::FlowMapping => {
                self.decode_mapping(node, false, state, depth + 1)
            }
            YamlNodeKind::Sequence | YamlNodeKind::FlowSequence => {
                self.decode_sequence(node, false, state, depth + 1)
            }
            YamlNodeKind::Scalar(style) => self.decode_scalar(node, style, state),
            YamlNodeKind::BlockScalar => self.decode_block_scalar(node, state),
            YamlNodeKind::Document
            | YamlNodeKind::Pair
            | YamlNodeKind::FlowPair
            | YamlNodeKind::Item
            | YamlNodeKind::Comment
            | YamlNodeKind::DocumentEnd => None,
        }
    }

    fn decode_pair_value(
        &mut self,
        pair: NodeIx,
        key_node: NodeIx,
        sel: &Predicate,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        let Some(child) = self
            .document
            .children(pair)
            .iter()
            .copied()
            .find(|child| *child != key_node)
        else {
            return Some(Value::nil());
        };
        let child_sel = self.selection_guard(child, state);
        if child_sel.contains_approximation() {
            return None;
        }
        if child_sel == Predicate::False {
            return Some(Value::nil());
        }
        let inner = self.decode_node(child, state, depth + 1)?;
        if child_sel == *sel || child_sel == Predicate::True {
            return Some(inner);
        }
        let decision =
            state
                .heap
                .arena
                .decision(child_sel.clone(), child_sel.negated(), Coverage::Exact);
        Some(Value::select(decision, inner, Value::nil()))
    }

    fn decode_mapping_key(&self, key_node: NodeIx) -> Option<(String, HelmYamlKeyKind)> {
        if self.document.has_hole(key_node)
            || !matches!(self.document.kind(key_node), Some(YamlNodeKind::Scalar(_)))
        {
            return None;
        }
        let text = self.document.node_text(key_node)?;
        match helm_yaml_mapping_key(text) {
            HelmYamlMappingKey::Key { name, kind } => Some((name, kind)),
            HelmYamlMappingKey::Merge | HelmYamlMappingKey::Unknown => None,
        }
    }

    fn decode_mapping(
        &mut self,
        index: NodeIx,
        is_root: bool,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        if depth >= MAX_DECODE_DEPTH || !self.budget.charge(1) {
            return None;
        }
        if !self.document.indentless_sequences(index).is_empty() {
            return None;
        }
        let is_block = self.document.kind(index) == Some(YamlNodeKind::Mapping);
        let mut fields = BTreeMap::<String, Field>::new();
        let mut key_kinds = BTreeMap::<String, HelmYamlKeyKind>::new();
        let mut base: Option<(ValuesPath, Value)> = None;
        let mut any_present = Vec::new();
        for &pair in self.document.children(index) {
            if !self.budget.charge(1) {
                return None;
            }
            if matches!(
                self.document.kind(pair),
                Some(YamlNodeKind::Comment | YamlNodeKind::DocumentEnd)
            ) {
                continue;
            }
            if let Some(placement) = self.document.serialization(pair) {
                if placement.shape != PayloadShape::Mapping || placement.sequence {
                    return None;
                }
                let sel = self.term_selection_guard(&placement.term, state);
                if sel.contains_approximation() {
                    return None;
                }
                if sel == Predicate::False {
                    continue;
                }
                let spliced = self.decode_serialized_root(
                    Decoder::YamlMap,
                    "fromYaml",
                    &placement.term,
                    state,
                    depth,
                )?;
                let spliced = self.extract_guarded_map(spliced)?;
                self.apply_member_splice(
                    spliced,
                    &sel,
                    &mut fields,
                    &mut key_kinds,
                    &mut base,
                    state,
                )?;
                any_present.push(sel);
                continue;
            }
            self.decode_mapping_literal_pair(
                pair,
                &mut fields,
                &mut key_kinds,
                base.as_ref(),
                &mut any_present,
                state,
                depth,
            )?;
        }
        if is_root
            && self.document.has_trailing_content()
            && !any_present.contains(&Predicate::True)
        {
            return None;
        }
        let map = finalize_decoded_mapping(fields, base, self.influences, state)?;
        if !is_root && is_block && !any_present.contains(&Predicate::True) {
            let has_any = state
                .heap
                .arena
                .predicate_memo
                .normalize(Predicate::Or(any_present));
            if has_any.contains_approximation() {
                return None;
            }
            if has_any == Predicate::False {
                return Some(Value::nil());
            }
            if has_any != Predicate::True {
                let decision =
                    state
                        .heap
                        .arena
                        .decision(has_any.clone(), has_any.negated(), Coverage::Exact);
                return Some(Value::select(decision, map, Value::nil()));
            }
        }
        Some(map)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "literal pair decoding updates the enclosing mapping accumulators in place"
    )]
    fn decode_mapping_literal_pair(
        &mut self,
        pair: NodeIx,
        fields: &mut BTreeMap<String, Field>,
        key_kinds: &mut BTreeMap<String, HelmYamlKeyKind>,
        base: Option<&(ValuesPath, Value)>,
        any_present: &mut Vec<Predicate>,
        state: &mut State,
        depth: usize,
    ) -> Option<()> {
        let key_node = self.document.mapping_key(pair)?;
        let (key_name, key_kind) = self.decode_mapping_key(key_node)?;
        if key_kinds
            .get(&key_name)
            .is_some_and(|existing| *existing != key_kind)
            || (base.is_some() && key_kind != HelmYamlKeyKind::String)
        {
            return None;
        }
        key_kinds.insert(key_name.clone(), key_kind);
        let sel = self.selection_guard(key_node, state);
        if sel.contains_approximation() {
            return None;
        }
        if sel == Predicate::False {
            return Some(());
        }
        let value = self.decode_pair_value(pair, key_node, &sel, state, depth)?;
        any_present.push(sel.clone());
        if sel == Predicate::True {
            fields.insert(key_name, Field::Present(value));
        } else {
            let prev = previous_field(fields, base, &key_name, state);
            let decision = state
                .heap
                .arena
                .decision(sel.clone(), sel.negated(), Coverage::Exact);
            fields.insert(
                key_name,
                Field::select(decision, Field::Present(value), prev),
            );
        }
        Some(())
    }

    fn extract_guarded_map(&mut self, value: Value) -> Option<Value> {
        let mut current = value;
        for _ in 0..8 {
            match current.node.as_ref() {
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map {
                            view: _,
                            target: Some(_),
                        },
                    origin: _,
                }) => return Some(current),
                ValueNode::Select { decision, yes, no } => {
                    if decision.coverage != Coverage::Exact {
                        return None;
                    }
                    let yes_is_map = is_map_or_select_to_map(yes, 0);
                    let no_is_map = is_map_or_select_to_map(no, 0);
                    if yes_is_map && !no_is_map && !decision.when_true.contains_approximation() {
                        self.extra_guards.push(decision.when_true.clone());
                        current = yes.clone();
                        continue;
                    }
                    if no_is_map && !yes_is_map && !decision.when_false.contains_approximation() {
                        self.extra_guards.push(decision.when_false.clone());
                        current = no.clone();
                        continue;
                    }
                    return None;
                }
                ValueNode::Leaf(_) => return None,
            }
        }
        None
    }

    fn apply_member_splice(
        &mut self,
        spliced: Value,
        sel: &Predicate,
        fields: &mut BTreeMap<String, Field>,
        key_kinds: &mut BTreeMap<String, HelmYamlKeyKind>,
        base: &mut Option<(ValuesPath, Value)>,
        state: &mut State,
    ) -> Option<()> {
        let id = state.map_target(&spliced)?;
        let data = state.heap.version.object(&id)?.data.clone();
        let ObjectData::Map {
            fields: splice_fields,
            remainder,
        } = data
        else {
            return None;
        };
        match remainder {
            Remainder::Closed => {
                for (key, field) in splice_fields.iter() {
                    if !self.budget.charge(1) {
                        return None;
                    }
                    let field = state.consumed_field(field);
                    if matches!(field, Field::Absent) {
                        continue;
                    }
                    if key_kinds
                        .get(key)
                        .is_some_and(|existing| *existing != HelmYamlKeyKind::String)
                    {
                        return None;
                    }
                    key_kinds.insert(key.clone(), HelmYamlKeyKind::String);
                    let prev = previous_field(fields, base.as_ref(), key, state);
                    let overlaid = overlay_spliced_field(&field, &prev, 0);
                    if *sel == Predicate::True {
                        fields.insert(key.clone(), overlaid);
                    } else {
                        let decision =
                            state
                                .heap
                                .arena
                                .decision(sel.clone(), sel.negated(), Coverage::Exact);
                        fields.insert(key.clone(), Field::select(decision, overlaid, prev));
                    }
                }
                Some(())
            }
            Remainder::Layered(layers)
                if splice_fields.is_empty()
                    && !layers.has_merges()
                    && *sel == Predicate::True
                    && base.is_none() =>
            {
                if key_kinds
                    .values()
                    .any(|kind| *kind != HelmYamlKeyKind::String)
                {
                    return None;
                }
                let path = layers.decoded_input()?.clone();
                // YAML last-key-wins overwrites any earlier sibling key present in `path`,
                // even when the spliced member is empty (`""`, `false`, `0`, `null`).
                for (key, prev) in fields.iter_mut() {
                    if !self.budget.charge(1) {
                        return None;
                    }
                    let has_key = state.input_decision(Guard::HasKey {
                        path: path.clone(),
                        key: key.clone(),
                    });
                    let member = state.field(&spliced, key);
                    let prior = std::mem::replace(prev, Field::Absent);
                    *prev = Field::select(has_key, Field::Present(member), prior);
                }
                *base = Some((path, spliced));
                Some(())
            }
            _ => None,
        }
    }

    fn decode_sequence(
        &mut self,
        index: NodeIx,
        is_root: bool,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        if depth >= MAX_DECODE_DEPTH || !self.budget.charge(1) {
            return None;
        }
        let mut items = Vec::new();
        for &child in self.document.children(index) {
            if items.len() >= MAX_DECODE_SEQUENCE_ITEMS || !self.budget.charge(1) {
                return None;
            }
            let kind = self.document.kind(child)?;
            if matches!(kind, YamlNodeKind::Comment | YamlNodeKind::DocumentEnd) {
                continue;
            }
            if self.selection_guard(child, state) != Predicate::True {
                return None;
            }
            let item = if kind == YamlNodeKind::Item {
                if self.document.serialization(child).is_some() {
                    return None;
                }
                let inner = self
                    .document
                    .children(child)
                    .iter()
                    .copied()
                    .find(|nested| {
                        !matches!(
                            self.document.kind(*nested),
                            Some(YamlNodeKind::Comment | YamlNodeKind::DocumentEnd)
                        )
                    });
                match inner {
                    Some(nested) => {
                        let nested_sel = self.selection_guard(nested, state);
                        if nested_sel.contains_approximation() {
                            return None;
                        }
                        if nested_sel == Predicate::False {
                            Value::nil()
                        } else {
                            let decoded = self.decode_node(nested, state, depth + 1)?;
                            if nested_sel == Predicate::True {
                                decoded
                            } else {
                                let decision = state.heap.arena.decision(
                                    nested_sel.clone(),
                                    nested_sel.negated(),
                                    Coverage::Exact,
                                );
                                Value::select(decision, decoded, Value::nil())
                            }
                        }
                    }
                    None => Value::nil(),
                }
            } else {
                self.decode_node(child, state, depth + 1)?
            };
            items.push(item);
        }
        if is_root && self.document.has_trailing_content() && items.is_empty() {
            return None;
        }
        let mut seq = Value::sequence(items);
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = Rc::make_mut(&mut seq.node)
        {
            sequence.capacity = None;
        }
        Some(seq)
    }

    fn decode_serialized_value(
        &mut self,
        term: &super::yaml::PlacedTerm<'a>,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        let node = term.emitted_node()?;
        self.decode_output_node(
            node,
            OutputDecodeMode::SerializedValue { yaml_depth: depth },
            state,
            0,
        )
    }

    fn decode_scalar(
        &mut self,
        node: NodeIx,
        style: ScalarStyle,
        state: &mut State,
    ) -> Option<Value> {
        if !self.document.has_hole(node) {
            let text = self.document.node_text(node)?;
            let parsed = decode_scalar_literal(text, style)?;
            return Some(decode(&parsed, state));
        }
        match style {
            ScalarStyle::Plain => {
                let holes = self.document.holes(node);
                if let [hole] = holes.as_slice()
                    && self.document.covers(hole, node)
                {
                    let emitted = hole.emitted_node()?;
                    return self.decode_output_node(
                        emitted,
                        OutputDecodeMode::PlainScalar,
                        state,
                        0,
                    );
                }
                let inputs = self.node_hole_inputs(node);
                Some(self.origin.unknown_scalar(state, inputs))
            }
            ScalarStyle::DoubleQuoted | ScalarStyle::SingleQuoted => {
                let quote = if style == ScalarStyle::DoubleQuoted {
                    "\""
                } else {
                    "'"
                };
                if let Some(pieces) = self.document.pieces(node)
                    && let [
                        Piece::Literal(open),
                        Piece::Hole(hole),
                        Piece::Literal(close),
                    ] = pieces.as_slice()
                    && *open == quote
                    && *close == quote
                    && let Some(emitted) = hole.emitted_node()
                    && let Some(decoded) = self.decode_output_node(
                        emitted,
                        OutputDecodeMode::QuotedScalar(style),
                        state,
                        0,
                    )
                {
                    return Some(decoded);
                }
                let inputs = self.node_hole_inputs(node);
                Some(self.origin.generic_string(inputs))
            }
        }
    }

    fn decode_block_scalar(&mut self, node: NodeIx, state: &mut State) -> Option<Value> {
        if !self.document.has_hole(node) {
            let text = self.document.node_text(node)?;
            let parent_col = self
                .document
                .parent(node)
                .and_then(|parent| self.document.node_column(parent))
                .unwrap_or(0);
            let wrapped = format!("{}k: {text}", " ".repeat(parent_col));
            let parsed = decode_yaml_literal_value(&wrapped)?;
            let inner = parsed.as_object()?.get("k")?;
            return Some(decode(inner, state));
        }
        let inputs = self.node_hole_inputs(node);
        Some(self.origin.generic_string(inputs))
    }

    fn node_hole_inputs(&self, node: NodeIx) -> BTreeSet<ValuesPath> {
        let mut inputs = BTreeSet::new();
        for hole in self.document.holes(node) {
            inputs.extend(hole.inputs());
        }
        inputs
    }

    fn decode_output_node(
        &mut self,
        node: &OutputNode,
        mode: OutputDecodeMode<'_>,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        if depth >= 16 || !self.budget.charge(1) {
            return None;
        }
        match node.content() {
            TextPart::Frozen(frozen) => match mode {
                OutputDecodeMode::SerializedRoot {
                    decoder,
                    function,
                    yaml_depth,
                } => Some(super::operations::deserialize_value(
                    decoder,
                    function,
                    frozen,
                    self.influences,
                    state,
                    yaml_depth + 1,
                )),
                OutputDecodeMode::SerializedValue { yaml_depth } => {
                    deserialize_yaml_node(frozen, state, yaml_depth + 1)
                }
                OutputDecodeMode::PlainScalar => {
                    Some(decode_plain_hole(&frozen.value, self.origin, state, 0))
                }
                OutputDecodeMode::QuotedScalar(_) => {
                    Some(decode_quoted_hole(&frozen.value, self.origin, state, 0))
                }
            },
            TextPart::Bytes(bytes) => match mode {
                OutputDecodeMode::SerializedRoot {
                    decoder,
                    function: _,
                    yaml_depth: _,
                } => decode_literal(decoder, bytes, state),
                OutputDecodeMode::SerializedValue { yaml_depth: _ } => {
                    let parsed = decode_yaml_literal_value(bytes)?;
                    Some(decode(&parsed, state))
                }
                OutputDecodeMode::PlainScalar => {
                    let parsed = decode_scalar_literal(bytes, ScalarStyle::Plain)?;
                    Some(decode(&parsed, state))
                }
                OutputDecodeMode::QuotedScalar(style) => {
                    let quote = if style == ScalarStyle::DoubleQuoted {
                        "\""
                    } else {
                        "'"
                    };
                    let wrapped = format!("{quote}{bytes}{quote}");
                    let parsed = decode_scalar_literal(&wrapped, style)?;
                    Some(decode(&parsed, state))
                }
            },
            TextPart::Select { decision, yes, no } => {
                let FrozenTest {
                    id: _,
                    when_true,
                    when_false,
                    coverage,
                    capability: _,
                    runtime: _,
                    string_check: _,
                } = decision.as_ref();
                if *coverage != Coverage::Exact
                    || when_true.contains_approximation()
                    || when_false.contains_approximation()
                {
                    return None;
                }
                let yes_node = yes.parts.single()?;
                let no_node = no.parts.single()?;
                let yes_val = self.decode_output_node(yes_node, mode, state, depth + 1)?;
                let no_val = self.decode_output_node(no_node, mode, state, depth + 1)?;
                Some(Value::select(Rc::clone(decision), yes_val, no_val))
            }
            TextPart::Unknown(_) | TextPart::Repeat(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
enum OutputDecodeMode<'a> {
    SerializedRoot {
        decoder: Decoder,
        function: &'a str,
        yaml_depth: usize,
    },
    SerializedValue {
        yaml_depth: usize,
    },
    PlainScalar,
    QuotedScalar(ScalarStyle),
}

fn is_map_or_select_to_map(value: &Value, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(_),
                },
            origin: _,
        }) => true,
        ValueNode::Select { decision, yes, no } => {
            decision.coverage == Coverage::Exact
                && (is_map_or_select_to_map(yes, depth + 1)
                    || is_map_or_select_to_map(no, depth + 1))
        }
        ValueNode::Leaf(_) => false,
    }
}

fn decode_yaml_literal_value(text: &str) -> Option<serde_json::Value> {
    match helm_yaml_document(text) {
        HelmYamlDocument::Decoded { value, unknown } if unknown.is_empty() => Some(value),
        HelmYamlDocument::Decoded { .. } | HelmYamlDocument::Failed(_) => None,
    }
}

fn decode_scalar_literal(text: &str, style: ScalarStyle) -> Option<serde_json::Value> {
    match style {
        ScalarStyle::Plain => {
            let parsed = decode_yaml_literal_value(&format!("k: {text}\n"))?;
            parsed.as_object()?.get("k").cloned()
        }
        ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted => decode_yaml_literal_value(text),
    }
}

/// Decodes a single-hole YAML plain scalar (`a: {{ expr }}`) matching real Helm 4.2.3 YAML 1.1 and
/// Go `<no value>` semantics.
fn decode_plain_hole(
    value: &Value,
    origin: DecodedOrigin<'_>,
    state: &mut State,
    depth: usize,
) -> Value {
    if depth >= 16 {
        return origin.unknown_scalar(state, value.inputs());
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            decode_plain_hole(yes, origin, state, depth + 1),
            decode_plain_hole(no, origin, state, depth + 1),
        ),
        ValueNode::Leaf(Leaf { datum, origin: _ }) => {
            if let Some(constant) = value.constant() {
                return match constant {
                    GuardValue::Null => Value::string("<no value>")
                        .with_influences(value.inputs(), lost!(flat Decode)),
                    GuardValue::Bool(flag) => Value::literal(GuardValue::Bool(*flag)),
                    GuardValue::Int(_) | GuardValue::Float(_) => {
                        Value::scalar(ScalarType::Float64, None)
                            .with_influences(value.inputs(), lost!(flat Decode))
                    }
                    GuardValue::String(text) => {
                        match decode_scalar_literal(text, ScalarStyle::Plain) {
                            Some(parsed) => decode(&parsed, state),
                            None => origin.unknown_scalar(state, value.inputs()),
                        }
                    }
                };
            }
            match datum {
                Datum::Text(text) => match text.term() {
                    TextTerm::Quote { value: quoted } => decode_quote_term(quoted, origin, state),
                    _ => origin.unknown_scalar(state, value.inputs()),
                },
                Datum::Scalar {
                    go_type,
                    content: _,
                } => match go_type {
                    ScalarType::Bool => value.clone(),
                    ScalarType::Invalid | ScalarType::Nil => Value::string("<no value>")
                        .with_influences(value.inputs(), lost!(flat Decode)),
                    ScalarType::Int
                    | ScalarType::Int64
                    | ScalarType::Uint8
                    | ScalarType::Uint64
                    | ScalarType::Float64 => Value::scalar(ScalarType::Float64, None)
                        .with_influences(value.inputs(), lost!(flat Decode)),
                    ScalarType::String | ScalarType::Complex128 => {
                        origin.unknown_scalar(state, value.inputs())
                    }
                },
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::InputNonMap,
                    aliases: _,
                }) => {
                    let Some(path) = value.identity() else {
                        return origin.unknown_scalar(state, value.inputs());
                    };
                    let influences = BTreeSet::from([path.clone()]);
                    let is_bool = state.input_decision(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "boolean".to_owned(),
                    });
                    let is_number = state.input_decision(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "number".to_owned(),
                    });
                    let nil_pred = super::kinds::input_nil_predicate(path);
                    let is_nil = state.heap.arena.decision(
                        nil_pred.clone(),
                        nil_pred.negated(),
                        Coverage::Exact,
                    );
                    let bool_val = Value::scalar(
                        ScalarType::Bool,
                        Some(ScalarContent::Identity(path.clone())),
                    );
                    let scalar_proxy = Value::scalar(
                        ScalarType::Float64,
                        Some(ScalarContent::Identity(path.clone())),
                    );
                    let num_val = Value::scalar(ScalarType::Float64, None).derived(
                        state.heap.freeze(&scalar_proxy),
                        ValueOperation::DecodedNumber,
                    );
                    let no_value = Value::string("<no value>")
                        .with_influences(influences.clone(), lost!(flat Decode));
                    let other = origin.unknown_scalar(state, influences);
                    Value::select(
                        is_bool,
                        bool_val,
                        Value::select(is_nil, no_value, Value::select(is_number, num_val, other)),
                    )
                }
                _ => origin.unknown_scalar(state, value.inputs()),
            }
        }
    }
}

/// Decodes `a: {{ expr | quote }}` in YAML: Sprig `quote` emits empty bytes on `nil` (YAML `null`)
/// and escapes every Go string losslessly into a YAML double-quoted string.
fn decode_quote_term(quoted: &FrozenValue, origin: DecodedOrigin<'_>, state: &mut State) -> Value {
    let inputs = quoted.inputs();
    let generic_string = || origin.generic_string(inputs.clone());
    let non_nil = match quoted.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: ScalarType::String,
                    content: _,
                }
                | Datum::Text(_),
            origin: _,
        }) => quoted.value.clone(),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::InputNonMap,
                    aliases: _,
                }),
            origin: _,
        }) => {
            if let Some(path) = quoted.identity() {
                let is_string = state.input_decision(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "string".to_owned(),
                });
                let str_val = Value::scalar(
                    ScalarType::String,
                    Some(ScalarContent::Identity(path.clone())),
                );
                Value::select(is_string, str_val, generic_string())
            } else {
                generic_string()
            }
        }
        _ => generic_string(),
    };
    match quote_nil_condition(quoted) {
        Some(nil) if nil == Predicate::True => {
            Value::nil().with_influences(inputs, lost!(flat Decode))
        }
        Some(nil) if nil == Predicate::False => non_nil,
        Some(nil) if !nil.contains_approximation() => {
            let decision = state
                .heap
                .arena
                .decision(nil.clone(), nil.negated(), Coverage::Exact);
            Value::select(
                decision,
                Value::nil().with_influences(inputs, lost!(flat Decode)),
                non_nil,
            )
        }
        _ => {
            let decision =
                state
                    .heap
                    .arena
                    .decision(Predicate::False, Predicate::False, Coverage::Partial);
            Value::select(
                decision,
                Value::nil().with_influences(inputs, lost!(flat Decode)),
                non_nil,
            )
        }
    }
}

fn finalize_decoded_mapping(
    fields: BTreeMap<String, Field>,
    base: Option<(ValuesPath, Value)>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
) -> Option<Value> {
    if let Some((_, map)) = base {
        let id = state.map_target(&map)?;
        for (key, field) in fields {
            state.heap.write(&id, &key, field);
        }
        Some(map)
    } else {
        Some(fresh_map(
            MapFields {
                fields,
                remainder: Remainder::Closed,
            },
            influences.clone(),
            state,
        ))
    }
}

fn overlay_spliced_field(incoming: &Field, prev: &Field, depth: usize) -> Field {
    if depth >= 16 {
        return Field::Unknown;
    }
    match incoming {
        Field::Absent => prev.clone(),
        Field::Present(value) => Field::Present(value.clone()),
        Field::Unknown => Field::Unknown,
        Field::Select { decision, yes, no } => Field::select(
            Rc::clone(decision),
            overlay_spliced_field(yes, prev, depth + 1),
            overlay_spliced_field(no, prev, depth + 1),
        ),
    }
}

fn previous_field(
    fields: &BTreeMap<String, Field>,
    base: Option<&(ValuesPath, Value)>,
    key: &str,
    state: &mut State,
) -> Field {
    if let Some(prev) = fields.get(key) {
        return prev.clone();
    }
    if let Some((path, base_map)) = base {
        let has_key = state.input_decision(Guard::HasKey {
            path: path.clone(),
            key: key.to_owned(),
        });
        let member = state.field(base_map, key);
        return Field::select(has_key, Field::Present(member), Field::Absent);
    }
    Field::Absent
}

fn is_quoted_verbatim_literal(text: &str) -> bool {
    !text.chars().any(|ch| {
        matches!(ch, '\\' | '"' | '\'')
            || helm_schema_syntax::is_yaml_line_break(ch)
            || (ch.is_control() && ch != '\t')
    })
}

fn collect_verbatim_quoted_paths(
    value: &Value,
    paths: &mut BTreeSet<ValuesPath>,
    depth: usize,
) -> bool {
    if depth >= 16 {
        return false;
    }
    if let Some(GuardValue::String(text)) = value.constant() {
        return is_quoted_verbatim_literal(text);
    }
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            collect_verbatim_quoted_paths(yes, paths, depth + 1)
                && collect_verbatim_quoted_paths(no, paths, depth + 1)
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if let Some(path) = &origin.identity {
                paths.insert(path.clone());
                return true;
            }
            match datum {
                Datum::Text(text) => {
                    collect_verbatim_quoted_term_paths(text.term(), paths, depth + 1)
                }
                Datum::Scalar {
                    go_type:
                        ScalarType::Bool
                        | ScalarType::Int
                        | ScalarType::Int64
                        | ScalarType::Uint8
                        | ScalarType::Uint64
                        | ScalarType::Float64,
                    content: _,
                } => true,
                _ => false,
            }
        }
    }
}

fn collect_verbatim_quoted_term_paths(
    term: &TextTerm,
    paths: &mut BTreeSet<ValuesPath>,
    depth: usize,
) -> bool {
    if depth >= 16 {
        return false;
    }
    match term {
        TextTerm::Resolved { term, literal: _ } => {
            collect_verbatim_quoted_term_paths(term, paths, depth + 1)
        }
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => collect_verbatim_quoted_buffer_paths(graph, paths, depth + 1),
        TextTerm::Encoded { .. }
        | TextTerm::Indent { .. }
        | TextTerm::Quote { .. }
        | TextTerm::Yaml { .. }
        | TextTerm::Json { .. }
        | TextTerm::Tpl { .. } => false,
    }
}

fn collect_verbatim_quoted_buffer_paths(
    graph: &TextBuffer,
    paths: &mut BTreeSet<ValuesPath>,
    depth: usize,
) -> bool {
    if depth >= 16 {
        return false;
    }
    graph.parts.iter().all(|node| match node.content() {
        TextPart::Bytes(bytes) => is_quoted_verbatim_literal(bytes),
        TextPart::Frozen(frozen) => collect_verbatim_quoted_paths(&frozen.value, paths, depth + 1),
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => {
            collect_verbatim_quoted_buffer_paths(yes, paths, depth + 1)
                && collect_verbatim_quoted_buffer_paths(no, paths, depth + 1)
        }
        TextPart::Unknown(_) | TextPart::Repeat(_) => false,
    })
}

fn flow_stable_guard(paths: &BTreeSet<ValuesPath>) -> Predicate {
    Predicate::all(
        paths
            .iter()
            .map(|path| {
                Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: ValuePattern::YamlFlowStable.into(),
                })
            })
            .collect(),
    )
    .normalize_boolean()
}

/// Decodes a single-hole YAML quoted scalar (`a: "{{ expr }}"` or `a: '{{ expr }}'`).
///
/// Preserves string identity under `YamlFlowStable` (forbidding escapes and folded newlines),
/// and renders `nil` as `"<no value>"` per Go `text/template`.
fn decode_quoted_hole(
    value: &Value,
    origin: DecodedOrigin<'_>,
    state: &mut State,
    depth: usize,
) -> Value {
    let inputs = value.inputs();
    let generic_string = || origin.generic_string(inputs.clone());
    if depth >= 16 {
        return generic_string();
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            decode_quoted_hole(yes, origin, state, depth + 1),
            decode_quoted_hole(no, origin, state, depth + 1),
        ),
        ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
            Datum::Scalar {
                go_type: ScalarType::Invalid | ScalarType::Nil,
                content: _,
            } => Value::string("<no value>").with_influences(inputs, lost!(flat Decode)),
            Datum::Scalar {
                go_type: ScalarType::String,
                content: _,
            }
            | Datum::Text(_) => {
                if let Some(GuardValue::String(text)) = value.constant() {
                    return if is_quoted_verbatim_literal(text) {
                        value.clone()
                    } else {
                        generic_string()
                    };
                }
                let mut paths = BTreeSet::new();
                if !collect_verbatim_quoted_paths(value, &mut paths, 0) {
                    return generic_string();
                }
                let stable = flow_stable_guard(&paths);
                if stable == Predicate::True {
                    value.clone()
                } else {
                    let decision = state.heap.arena.decision(
                        stable.clone(),
                        stable.negated(),
                        Coverage::Exact,
                    );
                    Value::select(decision, value.clone(), generic_string())
                }
            }
            Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved | TypeCoverage::InputNonMap,
                aliases: _,
            }) => {
                let Some(path) = value.identity() else {
                    return generic_string();
                };
                let nil_pred = super::kinds::input_nil_predicate(path);
                let is_nil = state.heap.arena.decision(
                    nil_pred.clone(),
                    nil_pred.negated(),
                    Coverage::Exact,
                );
                let is_stable_string = Predicate::all(vec![
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "string".to_owned(),
                    }),
                    Predicate::from(Guard::MatchesValue {
                        path: path.clone(),
                        pattern: ValuePattern::YamlFlowStable.into(),
                    }),
                ])
                .normalize_boolean();
                let str_decision = state.heap.arena.decision(
                    is_stable_string.clone(),
                    is_stable_string.negated(),
                    Coverage::Exact,
                );
                let no_value =
                    Value::string("<no value>").with_influences(inputs.clone(), lost!(flat Decode));
                let str_val = Value::scalar(
                    ScalarType::String,
                    Some(ScalarContent::Identity(path.clone())),
                );
                Value::select(
                    is_nil,
                    no_value,
                    Value::select(str_decision, str_val, generic_string()),
                )
            }
            _ => generic_string(),
        },
    }
}
