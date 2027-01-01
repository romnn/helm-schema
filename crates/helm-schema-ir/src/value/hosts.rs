use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use base64::Engine as _;
use helm_schema_core::GuardValue;

use super::{
    Callee, Datum, Field, Invocation, Leaf, MapType, ObjectData, Origin, Reach, Remainder,
    ScalarType, State, TypeCoverage, UnknownValue, Value, ValueNode,
};
use crate::function_semantics::{Method, MethodReceiver};
use crate::losses::lost;

pub(super) fn method(receiver: &Value, name: &str) -> Method {
    let mut pending = vec![receiver];
    let mut resolved = None;
    for _ in 0..128 {
        let Some(value) = pending.pop() else {
            return resolved.unwrap_or_else(|| Method::Foreign(name.to_owned()));
        };
        let family = match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map { view, target: _ }
                    | Datum::Unknown(UnknownValue {
                        types: TypeCoverage::Map(view),
                        aliases: _,
                    }),
                origin: _,
            }) => match view {
                MapType::Values => MethodReceiver::Values,
                MapType::Files => MethodReceiver::Files,
                MapType::ApiVersions => MethodReceiver::ApiVersions,
                MapType::KubeVersion => MethodReceiver::KubeVersion,
                MapType::Semver => MethodReceiver::Semver,
                MapType::Interface | MapType::String | MapType::Capabilities => {
                    MethodReceiver::Other
                }
            },
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(UnknownValue {
                        types:
                            TypeCoverage::Unresolved
                            | TypeCoverage::InputNonMap
                            | TypeCoverage::Scalar(_)
                            | TypeCoverage::Sequence,
                        aliases: _,
                    }),
                origin: _,
            }) => MethodReceiver::Other,
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                pending.extend([yes, no]);
                continue;
            }
        };
        let next = Method::resolve(family, name);
        if resolved.as_ref().is_some_and(|previous| previous != &next) {
            return Method::Foreign(name.to_owned());
        }
        resolved = Some(next);
    }
    Method::Foreign(name.to_owned())
}

/// Whether a selector names a method of a host struct (`*common.Capabilities`,
/// `common.KubeVersion`, a parsed `*semver.Version`) rather than a field this model writes. Go's
/// selector looks a struct's method set up before its fields, and a struct has no absent keys:
/// any other name runs a method (`Capabilities.Copy`, `Version.MarshalText`), so it is dispatched
/// as a method call whose result is unknown, never read as a nil member.
pub(super) fn struct_method(receiver: &Value, key: &str, state: &State) -> bool {
    let ValueNode::Leaf(Leaf {
        datum:
            Datum::Map {
                view: MapType::Capabilities | MapType::KubeVersion | MapType::Semver,
                target: Some(target),
            },
        origin: _,
    }) = receiver.node.as_ref()
    else {
        return false;
    };
    state
        .heap
        .version
        .borrowed_object(target)
        .is_some_and(|object| match &object.data {
            ObjectData::Map {
                fields,
                remainder: _,
            } => !fields.contains_key(key),
            ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ }
            | ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => false,
        })
}

pub(super) fn transfer(invocation: &Invocation, state: &mut State) -> Value {
    let Callee::Method {
        receiver,
        descriptor,
    } = &invocation.callee
    else {
        return Value::unknown();
    };
    let inputs = match descriptor {
        Method::ValuesAsMap
        | Method::ValuesTable
        | Method::ValuesYaml
        | Method::SemverRewrite(_)
        | Method::Foreign(_) => state.heap.freeze(receiver).inputs(),
        Method::FilesGet
        | Method::FilesGetBytes
        | Method::FilesGlob
        | Method::FilesLines
        | Method::FilesAsConfig
        | Method::FilesAsSecrets
        | Method::ApiVersionsHas
        | Method::KubeVersionGitVersion
        | Method::KubeVersionString => BTreeSet::new(),
    };
    match descriptor {
        Method::ValuesAsMap => values_as_map(receiver, inputs, state),
        Method::ValuesTable => unknown_map(MapType::Values, inputs),
        Method::ValuesYaml => Value::with_influences(
            Value::scalar(ScalarType::String, None),
            inputs,
            lost!(flat HostMethod),
        ),
        Method::FilesGet
        | Method::FilesGetBytes
        | Method::FilesGlob
        | Method::FilesLines
        | Method::FilesAsConfig
        | Method::FilesAsSecrets => files_transfer(invocation, state),
        Method::ApiVersionsHas => {
            let value = readonly_unknown(TypeCoverage::Scalar(ScalarType::Bool));
            let Some(GuardValue::String(api)) = invocation
                .operands
                .first()
                .and_then(|operand| operand.value.constant())
            else {
                return value;
            };
            let known = state.heap.arena.api_versions.get();
            if known.is_some_and(|known| known.certainly_has(api)) {
                return Value::literal(GuardValue::Bool(true));
            }
            value.derived(
                state.heap.freeze(receiver),
                super::relationship::ValueOperation::Capability {
                    decision: state.heap.arena.capability_test(api.clone()),
                },
            )
        }
        Method::KubeVersionGitVersion => {
            let version = state.get_field(receiver, "Version");
            if state.heap.freeze(&version).go_type() == super::kinds::GoType::String {
                version
            } else {
                readonly_unknown(TypeCoverage::Scalar(ScalarType::String))
            }
        }
        Method::KubeVersionString => readonly_unknown(TypeCoverage::Scalar(ScalarType::String)),
        Method::SemverRewrite(_) | Method::Foreign(_) => {
            let mut reachable: Vec<_> = invocation
                .operands
                .iter()
                .map(|operand| operand.value.clone())
                .collect();
            reachable.push(receiver.clone());
            let inputs = super::operations::inputs(&reachable, state);
            super::operations::widen_operands(&reachable, state, lost!(flat HostMethod));
            if matches!(descriptor, Method::SemverRewrite(_)) {
                rewrite_receiver(receiver, &reachable, state);
            }
            Value::influenced(inputs, lost!(flat HostMethod))
        }
    }
}

/// A rewriting pointer method replaces its read-only receiver's fields with values decoded from
/// its operands; no other writer reaches the receiver.
pub(super) fn rewrite_receiver(receiver: &Value, operands: &[Value], state: &mut State) {
    let Some(target) = state.map_target(receiver) else {
        return;
    };
    let inputs = Rc::new(super::operations::inputs(operands, state));
    super::operations::widen_objects(BTreeSet::from([target]), &inputs, &Reach::empty(), state);
}

fn values_as_map(
    receiver: &Value,
    inputs: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    let target = state.map_target(receiver);
    let nonempty = target.as_ref().is_some_and(|target| {
        match state
            .heap
            .version
            .object(target)
            .as_deref()
            .map(|object| &object.data)
        {
            Some(ObjectData::Map {
                fields,
                remainder: _,
            }) => fields
                .values()
                .any(|field| matches!(state.consumed_field(field), Field::Present(_))),
            Some(
                ObjectData::Strings(_)
                | ObjectData::Opaque { reachable: _ }
                | ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                },
            )
            | None => false,
        }
    });
    let converted = match target {
        Some(target) => Value::with_influences(
            Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: Some(target),
            }),
            inputs.clone(),
            lost!(flat HostMethod),
        ),
        None => unknown_map(MapType::Interface, inputs.clone()),
    };
    match if nonempty {
        Some(true)
    } else {
        state.truth(receiver)
    } {
        Some(true) => converted,
        Some(false) => Value::with_influences(
            state.heap.map(Remainder::Closed),
            inputs,
            lost!(flat HostMethod),
        ),
        None => {
            let decision = state.test(receiver);
            let empty = Value::with_influences(
                state.heap.map(Remainder::Closed),
                inputs,
                lost!(flat HostMethod),
            );
            Value::select(decision, converted, empty)
        }
    }
}

fn unknown_map(
    view: MapType,
    inputs: std::collections::BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(UnknownValue {
                types: TypeCoverage::Map(view),
                aliases: Reach::Top,
            }),
            origin: Origin {
                lost: (!inputs.is_empty()).then_some(lost!(flat HostMethod)),
                read: None,
                derivation: None,
                identity: None,
                influences: inputs,
            },
        })),
    }
}

fn readonly_unknown(types: TypeCoverage) -> Value {
    Value::leaf(Datum::Unknown(UnknownValue {
        types,
        aliases: Reach::empty(),
    }))
}

pub(super) fn typed_map(mut value: Value, view: MapType, arena: &super::Arena) -> Value {
    match Rc::make_mut(&mut value.node) {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: existing,
                    target,
                },
            origin: _,
        }) => {
            *existing = view;
            if let Some(target) = target
                && !writable(view)
            {
                arena.read_only_objects.borrow_mut().insert(target.clone());
                if view == MapType::Semver {
                    arena.versions.borrow_mut().insert(target.clone());
                }
            }
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => return readonly_unknown(TypeCoverage::Map(view)),
    }
    value
}

#[tracing::instrument(skip_all)]
pub(super) fn file_catalogs(
    db: &crate::analysis_db::IrAnalysisDb,
    state: &mut State,
) -> BTreeMap<String, Value> {
    let mut catalogs = BTreeMap::new();
    for (chart, files) in db.chart_files() {
        let value = state.heap.map(Remainder::Closed);
        if let Some(target) = state.map_target(&value) {
            for (path, bytes) in files {
                state.heap.write(
                    &target,
                    path,
                    Field::Present(Value::byte_sequence(bytes.clone(), None)),
                );
            }
        }
        catalogs.insert(
            chart.clone(),
            typed_map(value, MapType::Files, &state.heap.arena),
        );
    }
    catalogs.entry(String::new()).or_insert_with(|| {
        let files = state.heap.map(Remainder::Closed);
        typed_map(files, MapType::Files, &state.heap.arena)
    });
    catalogs
}

// The six fields and their Go types come from chart/common/util.ToRenderValues. Helm validates
// the release name before rendering. The namespace is environment text in the installable
// Kubernetes namespace language (ADR 0072): its value stays unknown and no values guard is
// derived from it.
pub(super) fn release(state: &mut State, initial_fields: bool) -> Value {
    if !initial_fields {
        // Dependencies share this map in Helm; their writes are not yet imported across units.
        // Helm's initial Release holds only strings, Booleans and an integer: its unknown
        // members reference no object.
        return state.heap.map(super::layers::unknown_members(
            &Rc::new(BTreeSet::new()),
            &super::Reach::empty(),
        ));
    }
    let release = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&release) {
        let name = Value::scalar(
            ScalarType::String,
            Some(super::scalar_value::ScalarContent::StringDomain {
                pattern: std::borrow::Cow::Borrowed(
                    r"[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*",
                ),
                min_bytes: 1,
                max_bytes: 53,
            }),
        );
        for (field, value) in [
            ("Name", name),
            (
                "Namespace",
                Value::scalar(
                    ScalarType::String,
                    Some(super::scalar_value::ScalarContent::StringDomain {
                        pattern: std::borrow::Cow::Borrowed(
                            helm_schema_core::RELEASE_NAMESPACE_PATTERN,
                        ),
                        min_bytes: helm_schema_core::RELEASE_NAMESPACE_MIN_BYTES,
                        max_bytes: helm_schema_core::RELEASE_NAMESPACE_MAX_BYTES,
                    }),
                ),
            ),
            ("Service", Value::string("Helm")),
            (
                "IsInstall",
                readonly_unknown(TypeCoverage::Scalar(ScalarType::Bool)),
            ),
            (
                "IsUpgrade",
                readonly_unknown(TypeCoverage::Scalar(ScalarType::Bool)),
            ),
            (
                "Revision",
                readonly_unknown(TypeCoverage::Scalar(ScalarType::Int)),
            ),
        ] {
            state.heap.write(&target, field, Field::Present(value));
        }
    }
    release
}

pub(super) fn capabilities(state: &mut State) -> Value {
    let version = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&version) {
        for field in ["Version", "Major", "Minor"] {
            state.heap.write(
                &target,
                field,
                Field::Present(readonly_unknown(TypeCoverage::Scalar(ScalarType::String))),
            );
        }
    }
    let capabilities = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&capabilities) {
        state.heap.write(
            &target,
            "APIVersions",
            Field::Present(readonly_unknown(TypeCoverage::Map(MapType::ApiVersions))),
        );
        state.heap.write(
            &target,
            "KubeVersion",
            Field::Present(typed_map(version, MapType::KubeVersion, &state.heap.arena)),
        );
        state.heap.write(
            &target,
            "HelmVersion",
            Field::Present(readonly_unknown(TypeCoverage::Unresolved)),
        );
    }
    typed_map(capabilities, MapType::Capabilities, &state.heap.arena)
}

fn catalog(receiver: &Value, state: &mut State) -> Option<BTreeMap<String, Value>> {
    let target = state.map_target(receiver)?;
    let ObjectData::Map {
        fields,
        remainder: Remainder::Closed,
    } = &state.heap.version.object(&target)?.data
    else {
        return None;
    };
    let mut files = BTreeMap::new();
    for (name, field) in fields.iter() {
        match state.consumed_field(field) {
            Field::Present(value) => {
                files.insert(name.clone(), value);
            }
            Field::Absent => {}
            Field::Select {
                decision: _,
                yes: _,
                no: _,
            }
            | Field::Unknown => return None,
        }
    }
    Some(files)
}

pub(super) fn file_field(receiver: &Value, key: &str, state: &mut State) -> Option<Value> {
    if !matches!(
        receiver.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                view: MapType::Files,
                target: _
            } | Datum::Unknown(UnknownValue {
                types: TypeCoverage::Map(MapType::Files),
                aliases: _
            }),
            origin: _,
        })
    ) {
        return None;
    }
    Some(match catalog(receiver, state) {
        Some(files) => files
            .get(key)
            .cloned()
            .unwrap_or_else(Value::nil_byte_sequence),
        None => readonly_unknown(TypeCoverage::Sequence),
    })
}

fn bytes(value: &Value) -> Option<Vec<u8>> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Sequence(sequence),
        origin: _,
    }) = value.node.as_ref()
    else {
        return None;
    };
    Some(sequence_bytes(sequence)?.to_vec())
}

pub(super) fn sequence_bytes(sequence: &super::InterfaceSequence) -> Option<&[u8]> {
    sequence
        .storage
        .as_ref()?
        .bytes()?
        .get(sequence.start..sequence.start.checked_add(sequence.length)?)
}

#[tracing::instrument(skip_all)]
fn files_transfer(invocation: &Invocation, state: &mut State) -> Value {
    let Callee::Method {
        receiver,
        descriptor,
    } = &invocation.callee
    else {
        return readonly_unknown(TypeCoverage::Unresolved);
    };
    let result_type = match descriptor {
        Method::FilesGetBytes | Method::FilesLines => TypeCoverage::Sequence,
        Method::FilesGlob => TypeCoverage::Map(MapType::Files),
        Method::FilesGet | Method::FilesAsConfig | Method::FilesAsSecrets => {
            TypeCoverage::Scalar(ScalarType::String)
        }
        Method::ValuesAsMap
        | Method::ValuesTable
        | Method::ValuesYaml
        | Method::ApiVersionsHas
        | Method::KubeVersionGitVersion
        | Method::KubeVersionString
        | Method::SemverRewrite(_)
        | Method::Foreign(_) => return readonly_unknown(TypeCoverage::Unresolved),
    };
    let Some(files) = catalog(receiver, state) else {
        return readonly_unknown(result_type);
    };
    if matches!(descriptor, Method::FilesAsConfig | Method::FilesAsSecrets) {
        return flatten_files(files, descriptor == &Method::FilesAsSecrets, state);
    }
    let Some(GuardValue::String(name)) = invocation
        .operands
        .first()
        .and_then(|operand| operand.value.constant())
    else {
        return readonly_unknown(result_type);
    };
    if descriptor == &Method::FilesGlob {
        return glob_files(files, name, state);
    }
    let file = files.get(name);
    if descriptor == &Method::FilesGetBytes {
        return file
            .cloned()
            .unwrap_or_else(|| Value::byte_sequence(Vec::new(), Some(0)));
    }
    let Some(content) = file.map_or_else(|| Some(Vec::new()), bytes) else {
        return readonly_unknown(result_type);
    };
    let Ok(text) = std::str::from_utf8(&content) else {
        return readonly_unknown(result_type);
    };
    if descriptor == &Method::FilesGet {
        return Value::string(text);
    }
    if text.is_empty() {
        return string_slice(Vec::new(), state);
    }
    string_slice(
        text.strip_suffix('\n')
            .unwrap_or(text)
            .split('\n')
            .map(Value::string)
            .collect(),
        state,
    )
}

fn string_slice(items: Vec<Value>, state: &mut State) -> Value {
    let length = items.len();
    let backing = state
        .heap
        .allocate(ObjectData::Strings(items), super::Multiplicity::Singleton);
    Value::strings(backing, length)
}

fn file_glob(pattern: &str) -> Option<impl Fn(&str) -> bool + '_> {
    // Unsupported dialect features retain unknown coverage instead of guessing a file set.
    let recursive = pattern == "**"
        || pattern
            .strip_suffix("/**")
            .is_some_and(|prefix| !prefix.contains("**"));
    if pattern.contains(['[', ']', '\\']) || pattern.contains("**") && !recursive {
        return None;
    }
    // A final choice of literal suffixes shares one compiled prefix, even for long lists.
    let (prefix, suffixes) = match pattern.split_once('{') {
        None => (pattern, ""),
        Some((prefix, rest)) => {
            let suffixes = rest.strip_suffix('}')?;
            if !suffixes.contains(',')
                || suffixes.contains(['{', '}', '*', '?', '/'])
                || suffixes.split(',').any(str::is_empty)
            {
                return None;
            }
            (prefix, suffixes)
        }
    };
    if prefix.contains('}') {
        return None;
    }
    let prefix = glob::Pattern::new(prefix).ok()?;
    let options = glob::MatchOptions {
        require_literal_separator: true,
        require_literal_leading_dot: false,
        case_sensitive: true,
    };
    Some(move |name: &str| {
        suffixes.split(',').any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|stem| prefix.matches_with(stem, options))
        })
    })
}

fn glob_files(files: BTreeMap<String, Value>, pattern: &str, state: &mut State) -> Value {
    let Some(matches) = file_glob(pattern).filter(|_| {
        // Gobwas and Rust glob disagree on Unicode under the single-character wildcard.
        !pattern.contains('?') || files.keys().all(|name| name.is_ascii())
    }) else {
        return readonly_unknown(TypeCoverage::Map(MapType::Files));
    };
    let value = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&value) {
        for (name, content) in files {
            if matches(&name) {
                state.heap.write(&target, &name, Field::Present(content));
            }
        }
    }
    typed_map(value, MapType::Files, &state.heap.arena)
}

fn flatten_files(files: BTreeMap<String, Value>, secrets: bool, state: &mut State) -> Value {
    let mut contents = BTreeMap::new();
    for (name, value) in files {
        let Some(bytes) = bytes(&value) else {
            return readonly_unknown(TypeCoverage::Scalar(ScalarType::String));
        };
        let text = if secrets {
            base64::engine::general_purpose::STANDARD.encode(bytes)
        } else {
            let Ok(text) = String::from_utf8(bytes) else {
                return readonly_unknown(TypeCoverage::Scalar(ScalarType::String));
            };
            text
        };
        let name = name.rsplit('/').next().unwrap_or(&name).to_owned();
        if contents
            .get(&name)
            .is_some_and(|existing| existing != &text)
        {
            // Helm iterates a Go map, so colliding basenames have no single known winner.
            return readonly_unknown(TypeCoverage::Scalar(ScalarType::String));
        }
        contents.insert(name, text);
    }
    let value = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&value) {
        for (name, text) in contents {
            state
                .heap
                .write(&target, &name, Field::Present(Value::string(&text)));
        }
    }
    Value::frozen_text(
        super::text::TextTerm::Yaml {
            value: state.heap.freeze(&value),
            pretty: false,
        },
        BTreeSet::new(),
    )
}

pub(super) fn as_files(value: Value, arena: &super::Arena) -> Value {
    typed_map(value, MapType::Files, arena)
}

/// Whether a template can write the map in place. Sprig's mutating functions (`set`, `unset`,
/// `merge` and its variants) take `map[string]interface{}`, which `chartutil.Values` is assignable
/// to; the host structs (`*chartutil.Capabilities`, `*chartutil.KubeVersion`, a parsed
/// `*semver.Version`), the `VersionSet` slice, `Files` (`map[string][]byte`) and
/// `map[string]string` hold nothing such a function accepts. Only a parsed version's own rewriting
/// methods change it ([`Method::SemverRewrite`]).
pub(super) fn writable(view: MapType) -> bool {
    match view {
        MapType::Interface | MapType::Values => true,
        MapType::Files
        | MapType::ApiVersions
        | MapType::Capabilities
        | MapType::KubeVersion
        | MapType::Semver
        | MapType::String => false,
    }
}

pub(super) fn go_type(view: MapType) -> super::kinds::GoType {
    match view {
        MapType::Interface | MapType::String | MapType::Values | MapType::Files => {
            super::kinds::GoType::Map
        }
        MapType::ApiVersions => super::kinds::GoType::Slice,
        MapType::Capabilities | MapType::KubeVersion | MapType::Semver => {
            super::kinds::GoType::Unknown
        }
    }
}
