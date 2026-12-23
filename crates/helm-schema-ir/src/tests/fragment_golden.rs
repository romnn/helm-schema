//! Fragment placement laws for the Stage-B interpreter micro-cases: branchy
//! mappings, ranges over values, partial scalars, helper splices, block
//! scalars, and opaque taint. Each expected dump is a reviewed semantic
//! statement, not a regenerated snapshot; update it only with a reasoned
//! change.
//!
//! Reads are the set of `.Values` reads (condition, assignment and rendered
//! alike), each under the guards that execute it: Helm evaluates an `if`
//! condition whether or not it holds, so a condition read never carries its
//! own truthiness.

use crate::analysis_db::IrAnalysisDb;
use crate::fragment_eval::dump_document;
use crate::tests::expr_eval::observe_literals;
use crate::tests::guard_oracle::{assert_helm_verdicts, dnf_predicate, predicate_holds, value_at};
use crate::value::DocumentExecution;
use crate::value::yaml::Piece;
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{GuardValue, Predicate};
use helm_schema_syntax::YamlNodeKind;
use indoc::indoc;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use test_util::prelude::sim_assert_eq;

fn assert_fragment_dump(source: &str, helpers: &str, expected: &str) {
    let mut idx = DefineIndex::new();
    if !helpers.is_empty() {
        idx.add_file_source("_helpers.tpl", helpers);
    }
    let document =
        crate::tests::support::eval_complete_document(source, None, &IrAnalysisDb::new(&idx));
    sim_assert_eq!(have: dump_document(&document), want: expected);
}

fn execute_fragment(source: &str) -> DocumentExecution {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    crate::value::tests::execute_document(source, Some("templates/fragment.yaml"), &db)
}

pub(super) fn render_bound_yaml(
    source: &str,
    defines: &DefineIndex,
    values: &str,
) -> eyre::Result<Value> {
    let source = format!(
        r#"{{{{- $_ := set . "Values" {values} -}}}}{{{{- $_ := set . "Release" (dict "Name" "gap-k") -}}}}{source}"#
    );
    let execution = crate::value::tests::execute_document(
        &source,
        Some("templates/fragment.yaml"),
        &IrAnalysisDb::new(defines),
    );
    let mut rendered = execution.text();
    let (_, text) = rendered.next().ok_or_eyre("expected a successful render")?;
    eyre::ensure!(rendered.next().is_none(), "multiple renders for {values}");
    let yaml = text
        .exact_text()
        .ok_or_else(|| eyre::eyre!("unresolved render for {source}"))?;
    Ok(serde_yaml::from_str(&yaml)?)
}

pub(super) fn reads_path(
    execution: &DocumentExecution,
    path: &str,
    values: &Value,
) -> eyre::Result<bool> {
    for read in execution.reads() {
        if read.values_path.encode() == path
            && predicate_holds(&dnf_predicate(&read.condition), values)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn rendered_keys(
    execution: &DocumentExecution,
    values: &Value,
) -> eyre::Result<Vec<String>> {
    let mut keys = Vec::new();
    for document in execution.inspection_documents() {
        if !predicate_holds(&document.condition, values)? {
            continue;
        }
        for node in document.nodes().filter(|node| document.is_key(*node)) {
            if !predicate_holds(&document.placement_guard(node), values)? {
                continue;
            }
            let key = document
                .literal_key(node)
                .ok_or_eyre("expected a literal key")?;
            let mut path = vec![key];
            let mut ancestor = document.parent(node).and_then(|pair| document.parent(pair));
            while let Some(node) = ancestor {
                if document.kind(node) == Some(YamlNodeKind::Pair) {
                    let parent_key = document
                        .children(node)
                        .iter()
                        .copied()
                        .find(|child| document.is_key(*child))
                        .and_then(|child| document.literal_key(child))
                        .ok_or_eyre("expected a literal parent key")?;
                    path.push(parent_key);
                }
                ancestor = document.parent(node);
            }
            path.reverse();
            keys.push(path.join("."));
        }
    }
    Ok(keys)
}

fn rendered_item_count(execution: &DocumentExecution, values: &Value) -> eyre::Result<usize> {
    let mut items = 0;
    for document in execution.inspection_documents() {
        if !predicate_holds(&document.condition, values)? {
            continue;
        }
        for item in document
            .nodes()
            .filter(|node| document.kind(*node) == Some(YamlNodeKind::Item))
        {
            items += usize::from(predicate_holds(&document.placement_guard(item), values)?);
        }
    }
    Ok(items)
}

fn rendered_scalars(
    execution: &DocumentExecution,
    values: &Value,
    keys: &[&str],
) -> eyre::Result<Vec<String>> {
    let mut scalars = Vec::new();
    for document in execution.inspection_documents() {
        if !predicate_holds(&document.condition, values)? {
            continue;
        }
        for key in document.nodes().filter(|node| document.is_key(*node)) {
            if !document
                .literal_key(key)
                .is_some_and(|name| keys.contains(&name))
            {
                continue;
            }
            let pair = document.parent(key).ok_or_eyre("mapping pair")?;
            let node = document
                .children(pair)
                .iter()
                .copied()
                .find(|child| *child != key)
                .ok_or_eyre("scalar value")?;
            if !predicate_holds(&document.placement_guard(node), values)? {
                continue;
            }
            let mut spelling = String::new();
            for piece in document.pieces(node).ok_or_eyre("scalar pieces")? {
                match piece {
                    Piece::Literal(text) => spelling.push_str(text),
                    Piece::Hole(term) => {
                        let mut selected = BTreeSet::new();
                        for (condition, pieces) in term
                            .emitted_text_alternatives()
                            .ok_or_eyre("emitted scalar")?
                        {
                            if !predicate_holds(&condition, values)? {
                                continue;
                            }
                            let mut rendered = vec![String::new()];
                            for piece in pieces {
                                match piece {
                                    crate::value::yaml::EmittedPiece::Bytes(bytes) => {
                                        for item in &mut rendered {
                                            item.push_str(bytes);
                                        }
                                    }
                                    crate::value::yaml::EmittedPiece::Frozen(value) => {
                                        let mut parts = BTreeSet::new();
                                        for arm in value.alternatives() {
                                            if !predicate_holds(arm.condition(), values)? {
                                                continue;
                                            }
                                            let value = arm.value();
                                            let text = if let Some(text) = value.exact_text() {
                                                text
                                            } else {
                                                let path =
                                                    value.identity().ok_or_eyre("scalar source")?;
                                                value_at(values, path)?
                                                    .and_then(Value::as_str)
                                                    .ok_or_eyre("scalar probe string")?
                                                    .to_owned()
                                            };
                                            parts.insert(text);
                                        }
                                        let mut next = Vec::new();
                                        for prefix in &rendered {
                                            for part in &parts {
                                                next.push(format!("{prefix}{part}"));
                                            }
                                        }
                                        rendered = next;
                                    }
                                }
                            }
                            selected.extend(rendered);
                        }
                        sim_assert_eq!(have: selected.len(), want: 1, "values={values}");
                        spelling.push_str(selected.first().ok_or_eyre("selected spelling")?);
                    }
                }
            }
            scalars.push(spelling);
        }
    }
    Ok(scalars)
}

/// Branch alternatives merge under one mapping key; the second arm carries
/// the negation of the first arm's condition, and condition reads keep the
/// per-guard prefix rule.
#[test]
fn branchy_mapping_merges_guarded_entry_arms() {
    let source = indoc! {r#"
        metadata:
          name: static
          {{- if .Values.commonAnnotations }}
          annotations:
            checksum: fixed
          {{- else if .Values.legacyAnnotations }}
          annotations:
            legacy: "true"
          {{- end }}
    "#};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "metadata":
              when always:
                mapping:
                  key "name":
                    when always:
                      scalar [text{"static"}]
                  key "annotations":
                    when truthy(commonAnnotations):
                      mapping:
                        key "checksum":
                          when always:
                            scalar [text{"fixed"}]
                    when (truthy(legacyAnnotations) && !(truthy(commonAnnotations))):
                      mapping:
                        key "legacy":
                          when always:
                            scalar [text{"\"true\""}]
        reads:
          commonAnnotations []
          legacyAnnotations [not(commonAnnotations)]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// An embedded control scopes only the entries inside its source window.
#[test]
fn embedded_control_preserves_before_inside_after_order() -> eyre::Result<()> {
    let source = indoc! {r"
        item:
          before: {{ .Values.before }}
          {{- if .Values.outer }}
          branch:
            before: {{ .Values.branchBefore }}
            {{- if .Values.inner }}
            inside: {{ .Values.inside }}
            {{- end }}
            after: {{ .Values.branchAfter }}
          {{- end }}
          after: {{ .Values.after }}
    "};

    // Helm 4.2.3 keeps the two unguarded siblings in source order and rejects an
    // invalid plain spelling in the first sibling (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    for (outer, inner, keys) in [
        (false, true, &["item", "item.before", "item.after"][..]),
        (
            true,
            false,
            &[
                "item",
                "item.before",
                "item.branch",
                "item.branch.before",
                "item.branch.after",
                "item.after",
            ],
        ),
        (
            true,
            true,
            &[
                "item",
                "item.before",
                "item.branch",
                "item.branch.before",
                "item.branch.inside",
                "item.branch.after",
                "item.after",
            ],
        ),
    ] {
        let values = json!({
            "outer": outer, "inner": inner, "before": "FIRST", "after": "LAST",
            "branchBefore": "BRANCH-FIRST", "branchAfter": "BRANCH-LAST", "inside": "INSIDE",
        });
        sim_assert_eq!(have: rendered_keys(&execution, &values)?, want: keys.to_vec(), "values={values}");
    }
    assert_helm_verdicts(
        &execution.abort_predicate(),
        &[(
            json!({"outer": true, "inner": true, "before": "a: b", "after": "LAST",
            "branchBefore": "BRANCH-FIRST", "branchAfter": "BRANCH-LAST", "inside": "INSIDE"}),
            true,
        )],
    )
}

/// Nested controls jointly scope a container that escapes both regions.
#[test]
fn nested_embedded_controls_conjoin_their_conditions() -> eyre::Result<()> {
    let source = indoc! {r"
        {{- if .Values.outer }}
        {{- if .Values.inner }}
        - {{ .Values.value }}
        {{- end }}
        {{- end }}
    "};

    // Inspect the item in Helm's debug output before the manifest decoder
    // checks the document root (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    for (outer, inner) in [(true, true), (true, false), (false, true), (false, false)] {
        let values = json!({"outer": outer, "inner": inner, "value": "VALUE"});
        sim_assert_eq!(have: rendered_item_count(&execution, &values)?, want: usize::from(outer && inner), "values={values}");
    }
    Ok(())
}

/// Nested rotations keep every guard on the shared escaped item.
#[test]
fn double_rotation_adopts_the_shared_escaped_item_once() {
    let source = indoc! {r#"
        env:
        {{- if .Values.env }}
        {{- if kindIs "map" .Values.env }}
        - {{ merge (dict "name" "MERGED") .Values.env | toYaml | nindent 2 }}
        {{- else }}
        {{- toYaml .Values.env | nindent 0 }}
        {{- end }}
        {{- else }}
        {{- toYaml (list) | nindent 0 }}
        {{- end }}
    "#};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "env":
              when (truthy(env) && !(typeIs(env: object))):
                splice env fragment
              when !(truthy(env)):
                sequence:
              when always:
                sequence:
                  item:
                    when (truthy(env) && typeIs(env: object)):
                      mapping:
                        key "name":
                          when always:
                            scalar [text{"MERGED"}]
                    when (truthy(env) && typeIs(env: object)):
                      splice env fragment
        reads:
          env [truthy(env)]
          env [truthy(env), typeIs(env: object)]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// A shared escaped container advances through a wide control chain once per control.
#[test]
fn shared_container_advances_through_wide_control_chain() -> eyre::Result<()> {
    let mut source = String::new();
    for index in 0..64 {
        writeln!(source, "{{{{- if .Values.g{index} }}}}")?;
    }
    source.push_str("- name: fixed\n");
    for index in 0..128 {
        writeln!(source, "  child{index}: fixed")?;
    }
    for _ in 0..64 {
        source.push_str("{{- else }}\n");
        source.push_str("{{- end }}\n");
    }

    // Helm debug output has one item with all 128 children in source order
    // only when every condition holds (transfer/semantics-table.md).
    let execution = execute_fragment(&source);
    let reads = execution.reads();
    let all: serde_json::Map<String, Value> = (0..64)
        .map(|index| (format!("g{index}"), json!(true)))
        .collect();
    let mut expected = vec!["name".to_owned()];
    expected.extend((0..128).map(|index| format!("child{index}")));
    for first_false in [None, Some(0), Some(31), Some(63)] {
        let mut values = Value::Object(all.clone());
        if let Some(index) = first_false {
            values
                .as_object_mut()
                .ok_or_eyre("values object")?
                .remove(&format!("g{index}"));
        }
        let keys = rendered_keys(&execution, &values)?;
        let expected_keys = if first_false.is_none() {
            expected.as_slice()
        } else {
            &[]
        };
        sim_assert_eq!(have: keys, want: expected_keys.to_vec(), "first false flag {first_false:?}");
        if first_false.is_none() {
            sim_assert_eq!(have: rendered_item_count(&execution, &values)?, want: 1);
        }

        let mut executed = BTreeSet::new();
        for read in &reads {
            if predicate_holds(&dnf_predicate(&read.condition), &values)? {
                executed.insert(read.values_path.encode());
            }
        }
        let expected_reads = (0..=first_false.unwrap_or(63))
            .map(|index| format!("g{index}"))
            .collect::<BTreeSet<_>>();
        sim_assert_eq!(have: executed, want: expected_reads, "first false flag {first_false:?}");
    }
    Ok(())
}

/// Sibling adoption does not re-enter the control that performed it.
#[test]
fn sibling_adoption_advances_the_owned_control_boundary() -> eyre::Result<()> {
    let source = indoc! {r#"
        data:
        {{- if .Values.outer }}
        {{- if .Values.inner }}
          pre: fixed
          key:
            leaf: {{ .Values.leaf }}
        {{- end }}
        {{- else }}
        {{- include "chart.defaults" . | nindent 2 }}
        {{- end }}
    "#};

    // The isolated inspection cannot tell whether a sibling file defines the
    // helper. A complete chart inventory establishes the Helm abort on that arm
    // (transfer/semantics-table.md).
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let path = "fraginsp/templates/fragment.yaml";
    let charts = [crate::SymbolicChart {
        namespace: "fraginsp".to_owned(),
        values_path: helm_schema_core::ValuesPath::default(),
        enabled: Predicate::True,
        static_root_strings: std::collections::BTreeMap::new(),
    }];
    let mut verdict = Ok(());
    crate::value::project_chart_documents(
        vec![db.parsed_source(source, Some(path), path)],
        &db,
        &charts,
        |_, _, execution| {
            verdict = (|| {
                for (values, keys) in [
                    (
                        json!({"outer": true, "inner": true, "leaf": "LEAF"}),
                        Some(&["data", "data.pre", "data.key", "data.key.leaf"][..]),
                    ),
                    (json!({"outer": true}), Some(&["data"][..])),
                    (json!({"inner": true}), None),
                ] {
                    let aborted = predicate_holds(&execution.abort_predicate(), &values)?;
                    sim_assert_eq!(have: aborted, want: keys.is_none(), "values={values}");
                    if let Some(keys) = keys {
                        sim_assert_eq!(have: rendered_keys(execution, &values)?, want: keys.to_vec(), "values={values}");
                    }
                }
                Ok(())
            })();
        },
    );
    verdict
}

/// Deferred branch content does not re-enter an already-owned outer control.
#[test]
fn deferred_branch_carries_the_owned_control_boundary() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
        {{- if .Values.a }}
          key:
            leaf: fixed
        {{- else if .Values.b }}
            extra:
              inner: {{ .Values.inner }}
        {{- else }}
              x: {{ .Values.x }}
        {{- end }}
    "};

    // Helm accepts each indentation separately. A missing x still emits a null
    // key in the else arm (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    for (values, keys) in [
        (
            json!({"a": true, "b": true, "inner": "INNER", "x": "X"}),
            &["data", "data.key", "data.key.leaf"][..],
        ),
        (
            json!({"b": true, "inner": "INNER", "x": "X"}),
            &["data", "data.extra", "data.extra.inner"][..],
        ),
        (json!({"inner": "INNER", "x": "X"}), &["data", "data.x"][..]),
        (json!({}), &["data", "data.x"][..]),
    ] {
        sim_assert_eq!(have: rendered_keys(&execution, &values)?, want: keys.to_vec(), "values={values}");
    }
    Ok(())
}

/// A post-region child follows a conditional parent only on paths that render its header.
#[test]
fn deferred_child_bypasses_an_absent_parent_shell() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
        {{- if .Values.enabled }}
          parent:
            inside: fixed
        {{- else }}
        {{- end }}
            after: {{ .Values.after }}
    "};
    assert_after_paths(
        source,
        &[
            (
                serde_json::json!({"enabled": true, "after": "fixed"}),
                &["data", "parent", "after"],
            ),
            (
                serde_json::json!({"enabled": false, "after": "fixed"}),
                &["data", "after"],
            ),
        ],
    )
}

#[test]
fn a_yaml_nel_preserves_the_selected_parent_of_a_shared_child() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
        {{- if .Values.first }}
          # left<NEL>  first:
        {{- else }}
          # next<NEL>  second:
        {{- end }}
            after: fixed
    "}
    .replace("<NEL>", "\u{0085}");
    assert_after_paths(
        &source,
        &[
            (
                serde_json::json!({"first": true}),
                &["data", "first", "after"],
            ),
            (
                serde_json::json!({"first": false}),
                &["data", "second", "after"],
            ),
        ],
    )
}

fn assert_after_paths(source: &str, cases: &[(serde_json::Value, &[&str])]) -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution =
        crate::value::tests::execute_document(source, Some("templates/probe.yaml"), &db);
    for (values, expected) in cases {
        let mut paths = Vec::new();
        for document in execution.placed_documents() {
            if !predicate_holds(&document.condition, values)? {
                continue;
            }
            for key in document.nodes().filter(|&node| document.is_key(node)) {
                if document.literal_key(key) != Some("after")
                    || !predicate_holds(&document.placement_guard(key), values)?
                {
                    continue;
                }
                let mut path = Vec::new();
                let mut ancestor = document.parent(key);
                while let Some(node) = ancestor {
                    if document.kind(node) == Some(YamlNodeKind::Pair)
                        && let Some(key) = document
                            .children(node)
                            .iter()
                            .copied()
                            .find(|&child| document.is_key(child))
                        && let Some(name) = document.literal_key(key)
                    {
                        path.push(name.to_owned());
                    }
                    ancestor = document.parent(node);
                }
                path.reverse();
                paths.push(path);
            }
        }
        sim_assert_eq!(have: paths, want: vec![expected.to_vec()], "values={values}");
    }
    Ok(())
}

/// Deferred content falls back through adjacent conditional mapping shells in source order.
#[test]
fn deferred_child_uses_the_latest_rendered_adjacent_mapping_shell() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
        {{ if .Values.a }}
          first:
        {{ end }}
        {{ if .Values.b }}
          second:
        {{ end }}
            after: fixed
    "};
    assert_after_paths(
        source,
        &[
            (
                serde_json::json!({"a": true, "b": true}),
                &["data", "second", "after"],
            ),
            (
                serde_json::json!({"a": false, "b": true}),
                &["data", "second", "after"],
            ),
            (
                serde_json::json!({"a": true, "b": false}),
                &["data", "first", "after"],
            ),
            (
                serde_json::json!({"a": false, "b": false}),
                &["data", "after"],
            ),
        ],
    )
}

#[test]
fn independent_block_choices_keep_the_common_sibling() -> eyre::Result<()> {
    let mut source = String::from("data:");
    let mut values = serde_json::Map::new();
    for index in 0..8 {
        writeln!(source, "{{{{- if .Values.enabled{index} }}}}")?;
        writeln!(source, "  key{index}: fixed")?;
        source.push_str("{{- end }}");
        values.insert(
            format!("enabled{index}"),
            serde_json::Value::Bool(index % 2 == 0),
        );
    }
    writeln!(source)?;
    writeln!(source, "  after: {{{{ .Values.after | quote }}}}")?;
    values.insert("after".to_owned(), serde_json::json!("fixed"));
    assert_after_paths(
        &source,
        &[(serde_json::Value::Object(values), &["data", "after"])],
    )
}

/// Deferred content retains the earlier arm's trailing open mapping chain.
#[test]
fn deferred_child_uses_each_arm_trailing_open_mapping_chain() {
    let source = indoc! {r"
        data:
        {{ if .Values.x }}
          first:
            sub:
        {{ else }}
          second:
        {{ end }}
              after: fixed
    "};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
                  key "first":
                    when truthy(x):
                      mapping:
                        key "sub":
                          when always:
                            mapping:
                              key "after":
                                when always:
                                  scalar [text{"fixed"}]
                  key "second":
                    when !(truthy(x)):
                      mapping:
                        key "after":
                          when always:
                            scalar [text{"fixed"}]
        reads:
          x []
    "#};
    assert_fragment_dump(source, "", expected);
}

/// Alternative trailing chains retain their own indentation and containment metadata.
#[test]
fn deferred_child_preserves_complete_unequal_trailing_chains() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
        {{ if .Values.x }}
          first:
            sub:
        {{ else }}
          second:
              deep:
        {{ end }}
              after: fixed
    "};
    assert_after_paths(
        source,
        &[
            (
                serde_json::json!({"x": true}),
                &["data", "first", "sub", "after"],
            ),
            (
                serde_json::json!({"x": false}),
                &["data", "second", "after"],
            ),
        ],
    )
}

/// A later arm falls back to the open sibling that rendered before its control.
#[test]
fn later_arm_child_uses_an_earlier_open_sibling_shell() {
    let source = indoc! {r"
        data:
          zero:
        {{ if .Values.a }}
          first:
        {{ else }}
            extra: fixed
        {{ end }}
    "};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
                  key "zero":
                    when !(truthy(a)):
                      mapping:
                        key "extra":
                          when always:
                            scalar [text{"fixed"}]
                  key "first":
        reads:
          a []
    "#};
    assert_fragment_dump(source, "", expected);
}

/// Equal-indent items remain inside each arm's trailing open mapping shell.
#[test]
fn deferred_item_uses_each_arm_trailing_open_mapping_chain() {
    let source = indoc! {r"
        containers:
        {{ if .Values.x }}
        - name: a
          env:
        {{ else }}
        - name: b
          envFrom:
        {{ end }}
          - name: {{ .Values.entryName }}
    "};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "containers":
              when always:
                sequence:
                  item:
                    when truthy(x):
                      mapping:
                        key "name":
                          when always:
                            scalar [text{"a"}]
                        key "env":
                  item:
                    when !(truthy(x)):
                      mapping:
                        key "name":
                          when always:
                            scalar [text{"b"}]
                        key "envFrom":
                  item:
                    when !(truthy(x)):
                      mapping:
                        key "envFrom":
                          when always:
                            sequence:
                              item:
                                when always:
                                  mapping:
                                    key "name":
                                      when always:
                                        splice entryName scalar
                  item:
                    when truthy(x):
                      mapping:
                        key "env":
                          when always:
                            sequence:
                              item:
                                when always:
                                  mapping:
                                    key "name":
                                      when always:
                                        splice entryName scalar
        reads:
          x [truthy(x)]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// A same-indent deferred item is a sibling of an item parent in the open chain.
#[test]
fn deferred_equal_indent_item_is_not_nested_in_a_prior_item() {
    let source = indoc! {r"
        containers:
        {{ if .Values.x }}
        - name: first
          env:
            - name: old
        {{ end }}
            - name: {{ .Values.next }}
    "};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "containers":
              when always:
                sequence:
                  item:
                    when truthy(x):
                      mapping:
                        key "name":
                          when always:
                            scalar [text{"first"}]
                        key "env":
                          when always:
                            sequence:
                              item:
                                when always:
                                  mapping:
                                    key "name":
                                      when always:
                                        scalar [text{"old"}]
                  item:
                    when truthy(x):
                      mapping:
                        key "env":
                          when always:
                            sequence:
                              item:
                                when always:
                                  mapping:
                                    key "name":
                                      when always:
                                        splice next scalar
                  item:
                    when !(truthy(x)):
                      mapping:
                        key "name":
                          when always:
                            splice next scalar
        reads:
          x [truthy(x)]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// A node following a deferred nested control remains owned by that control's arm.
#[test]
fn deferred_nested_control_keeps_later_node_in_its_branch() {
    let source = indoc! {r#"
        data:
        {{- if .Values.direct }}
          direct: true
        {{- else }}
          env:
          - envVar:
              key: {{ required "key is required" .Values.key }}
          {{- if .Values.url }}
              value: {{ tpl .Values.url . }}
          {{- else }}
              value: fallback
          {{- end }}
              after: fixed
        {{- end }}
    "#};

    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
                  key "direct":
                    when truthy(direct):
                      scalar [text{"true"}]
                  key "env":
                    when !(truthy(direct)):
                      sequence:
                        item:
                          when always:
                            mapping:
                              key "envVar":
                                when always:
                                  mapping:
                                    key "key":
                                      when always:
                                        splice key scalar
                                    key "value":
                                      when truthy(url):
                                        splice url scalar
                                      when !(truthy(url)):
                                        scalar [text{"fallback"}]
                                    key "after":
                                      when always:
                                        scalar [text{"fixed"}]
        reads:
          direct [truthy(direct)]
          url [truthy(url), not(direct)]
    "#};

    assert_fragment_dump(source, "", expected);
}

/// An output-empty control remains beside the rendered nodes that supply its arms.
#[test]
fn empty_nested_control_keeps_escaped_arm_nodes_in_source_order() {
    let source = indoc! {r#"
        data:
          env:
          - envVar:
          {{- if .Values.direct }}
              key: DIRECT
          {{- else }}
              key: {{ required "key is required" .Values.key }}
          {{- if .Values.url }}
              value: {{ tpl .Values.url . }}
          {{- else }}
              value: fallback
          {{- end }}
          {{- end }}
              after: fixed
    "#};

    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
                  key "env":
                    when always:
                      sequence:
                        item:
                          when always:
                            mapping:
                              key "envVar":
                                when always:
                                  mapping:
                                    key "key":
                                      when truthy(direct):
                                        scalar [text{"DIRECT"}]
                                      when !(truthy(direct)):
                                        splice key scalar
                                    key "value":
                                      when (truthy(url) && !(truthy(direct))):
                                        splice url scalar
                                      when (!(truthy(direct)) && !(truthy(url))):
                                        scalar [text{"fallback"}]
                                    key "after":
                                      when always:
                                        scalar [text{"fixed"}]
        reads:
          direct [truthy(direct)]
          url [truthy(url), not(direct)]
    "#};

    assert_fragment_dump(source, "", expected);
}

/// A deeper output-empty control remains inside its open mapping container.
#[test]
fn deeper_empty_control_keeps_escaped_arm_nodes_in_parent() {
    let source = indoc! {r#"
        {{- if .Values.enabled }}
        data:
          before: fixed
          {{- if .Values.force }}
          password: {{ required "password is required" .Values.password }}
          {{- else }}
          password: generated
          {{- end }}
          after: fixed
        {{- end }}
    "#};

    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when truthy(enabled):
                mapping:
                  key "before":
                    when always:
                      scalar [text{"fixed"}]
                  key "password":
                    when truthy(force):
                      splice password scalar
                    when !(truthy(force)):
                      scalar [text{"generated"}]
                  key "after":
                    when always:
                      scalar [text{"fixed"}]
        reads:
          enabled [truthy(enabled)]
          force [truthy(enabled), truthy(force)]
    "#};

    assert_fragment_dump(source, "", expected);
}

/// An action in a mapping header sets the parent of both indented children.
#[test]
fn dynamic_action_line_key_opens_a_mapping_parent() -> eyre::Result<()> {
    let source = indoc! {r#"
        data:
        {{ if .Values.enabled }}
          {{ "chosen" }}:
            inside: fixed
        {{ else }}
        {{ end }}
            after: fixed
    "#};
    let execution = execute_fragment(source);
    for (enabled, keys) in [
        (
            true,
            &[
                "data",
                "data.chosen",
                "data.chosen.inside",
                "data.chosen.after",
            ][..],
        ),
        (false, &["data", "data.after"][..]),
    ] {
        let values = json!({"enabled": enabled});
        sim_assert_eq!(
            have: rendered_keys(&execution, &values)?,
            want: keys,
            "enabled={enabled}",
        );
        let mapped = if enabled {
            json!({"data": {"chosen": {"inside": "fixed", "after": "fixed"}}})
        } else {
            json!({"data": {"after": "fixed"}})
        };
        sim_assert_eq!(have: render_bound_yaml(source, &DefineIndex::new(), &format!(r#"(dict "enabled" {enabled})"#))?, want: mapped);
        assert!(reads_path(&execution, "enabled", &values)?);
    }
    Ok(())
}

/// Every output token before the colon contributes to one mapping key.
#[test]
fn multi_output_action_line_key_opens_one_mapping_parent() -> eyre::Result<()> {
    let source = indoc! {r#"
        data:
        {{ if .Values.enabled }}
          {{ "pre" }}-{{ "fix" }}:
            inside: fixed
        {{ else }}
        {{ end }}
            after: fixed
    "#};
    let execution = execute_fragment(source);
    for (enabled, keys) in [
        (
            true,
            &[
                "data",
                "data.pre-fix",
                "data.pre-fix.inside",
                "data.pre-fix.after",
            ][..],
        ),
        (false, &["data", "data.after"][..]),
    ] {
        let values = json!({"enabled": enabled});
        sim_assert_eq!(
            have: rendered_keys(&execution, &values)?,
            want: keys,
            "enabled={enabled}",
        );
        let mapped = if enabled {
            json!({"data": {"pre-fix": {"inside": "fixed", "after": "fixed"}}})
        } else {
            json!({"data": {"after": "fixed"}})
        };
        sim_assert_eq!(have: render_bound_yaml(source, &DefineIndex::new(), &format!(r#"(dict "enabled" {enabled})"#))?, want: mapped);
        assert!(reads_path(&execution, "enabled", &values)?);
    }
    Ok(())
}

/// A dynamic header's terminal indent width determines its structural parent.
#[test]
fn dynamic_action_line_key_uses_its_rendered_indent() {
    let source = indoc! {r#"
        data:
        {{ "chosen" | indent 2 }}:
            inside: fixed
    "#};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
                  key "chosen":
                    when always:
                      mapping:
                        key "inside":
                          when always:
                            scalar [text{"fixed"}]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// Adjacent embedded controls retain independent source windows at scale.
#[test]
fn adjacent_embedded_controls_use_independent_crossing_sets() -> eyre::Result<()> {
    let mut source = "data:\n".to_string();
    let mut expected = indoc! {r#"
        when always:
          mapping:
            key "data":
              when always:
                mapping:
    "#}
    .to_string();
    let mut reads = std::collections::BTreeSet::new();
    for index in 0..64 {
        write!(
            source,
            "{{{{- if .Values.g{index} }}}}\n  item{index}:\n    leaf{index}: fixed\n{{{{- else }}}}\n{{{{- end }}}}\n"
        )?;
        write!(
            expected,
            "          key \"item{index}\":\n            when truthy(g{index}):\n              mapping:\n                key \"leaf{index}\":\n                  when always:\n                    scalar [text{{\"fixed\"}}]\n"
        )?;
        reads.insert(format!("  g{index} []\n"));
    }
    expected.push_str("reads:\n");
    for read in reads {
        expected.push_str(&read);
    }

    assert_fragment_dump(&source, "", &expected);
    Ok(())
}

/// A range rendering scalar items splices the iterated list at the container
/// (plus per-item dot splices); a destructured range rendering templated
/// entries splices the source as a fragment, with the header read recorded.
/// The VALUE variable carries member identity (`$value` is `env.*`), so the
/// dynamic entry also splices the member scalar.
#[test]
fn range_over_values_splices_list_and_mapping_sources() {
    let source = indoc! {r"
        spec:
          args:
            {{- range .Values.extraArgs }}
            - {{ . | quote }}
            {{- end }}
          env:
            {{- range $key, $value := .Values.env }}
            {{ $key }}: {{ $value }}
            {{- end }}
    "};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "spec":
              when always:
                mapping:
                  key "args":
                    when always:
                      sequence:
                        item:
                          when range(extraArgs):
                            splice extraArgs.* scalar
                    when range(extraArgs):
                      splice extraArgs scalar
                  key "env":
                    when range(env):
                      splice env fragment
                    when always:
                      mapping:
                        key dynamic [splice env partial range-key]:
                          when range(env):
                            splice env.* scalar
        reads:
          env [range(env)]
    "#};
    assert_fragment_dump(source, "", expected);
}

/// A partial scalar keeps the order of splices and literal text across a default.
#[test]
fn partial_scalar_keeps_ordered_parts() -> eyre::Result<()> {
    let source = indoc! {r#"
        metadata:
          name: {{ .Values.prefix }}-{{ .Values.suffix }}
          host: {{ .Values.host | default "localhost" }}:8080
    "#};

    // Helm emits both name inputs around a single hyphen, and selects the
    // literal host before appending the port (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    for (values, wanted) in [
        (
            json!({"prefix": "LEFT", "suffix": "RIGHT"}),
            ["LEFT-RIGHT", "localhost:8080"],
        ),
        (
            json!({"prefix": "LEFT", "suffix": "RIGHT", "host": "named"}),
            ["LEFT-RIGHT", "named:8080"],
        ),
        (
            json!({"prefix": "right", "suffix": "left", "host": ""}),
            ["right-left", "localhost:8080"],
        ),
    ] {
        sim_assert_eq!(
            have: rendered_scalars(&execution, &values, &["name", "host"])?,
            want: wanted.to_vec(),
            "values={values}",
        );
    }
    assert_helm_verdicts(
        &execution.abort_predicate(),
        &[(
            json!({"prefix": "LEFT", "suffix": "RIGHT", "host": "a: b"}),
            true,
        )],
    )
}

/// Helper calls splice their memoized summary fragments: a scalar helper's
/// internal branch condition becomes the splice's arm condition, a
/// structured helper stays mapping entries, and helper-internal guard reads
/// surface pathlessly carrying their own decoded condition — the same
/// convention document-level condition reads always had.
#[test]
fn helper_splice_lowers_summary_branches_into_arms() {
    let helpers = indoc! {r#"
        {{- define "chart.fullname" -}}
        {{- if .Values.fullnameOverride -}}
        {{- .Values.fullnameOverride | trunc 63 -}}
        {{- else -}}
        {{- .Release.Name -}}
        {{- end -}}
        {{- end -}}
        {{- define "chart.labels" -}}
        app: {{ .Values.appName }}
        {{- end -}}
    "#};
    let source = indoc! {r#"
        metadata:
          name: {{ include "chart.fullname" . }}
          labels: {{- include "chart.labels" . | nindent 4 }}
    "#};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "metadata":
              when always:
                mapping:
                  key "name":
                    when truthy(fullnameOverride):
                      splice fullnameOverride scalar
                  key "labels":
                    when always:
                      mapping:
                        key "app":
                          when always:
                            scalar [splice appName scalar]
        reads:
          fullnameOverride [truthy(fullnameOverride)]
    "#};
    assert_fragment_dump(source, helpers, expected);
}

/// A block-scalar body reads its inputs without turning them into YAML child fields.
#[test]
fn block_scalar_body_is_render_suppressed() -> eyre::Result<()> {
    let source = indoc! {r"
        data:
          config.yaml: |
            port={{ .Values.port }}
            host=localhost
    "};
    let execution = execute_fragment(source);
    for (port, expected) in [
        (
            json!(4222),
            indoc! {"
            port=4222
            host=localhost
        "},
        ),
        (
            json!("host: local"),
            indoc! {"
            port=host: local
            host=localhost
        "},
        ),
    ] {
        let values = json!({"port": &port});
        sim_assert_eq!(
            have: rendered_keys(&execution, &values)?,
            want: vec!["data", "data.config.yaml"],
            "values={values}",
        );
        sim_assert_eq!(
            have: render_bound_yaml(source, &DefineIndex::new(), &format!(r#"(dict "port" {port})"#))?,
            want: json!({"data": {"config.yaml": expected}}),
            "values={values}",
        );
        assert!(!predicate_holds(&execution.abort_predicate(), &values)?);
        assert!(execution.reads().iter().any(|read| {
            read.values_path.encode() == "port" && read.condition.is_unconditional()
        }));
    }
    Ok(())
}

/// The inline conditional selects text in the sibling slot after `required` succeeds.
#[test]
fn opaque_taint_and_inline_region_arms() -> eyre::Result<()> {
    let source = indoc! {r#"
        metadata:
          name: {{ required "name is required" .Values.nameOverride }}
          kind: {{ if .Values.experimental }}Alpha{{ else }}Stable{{ end }}
    "#};

    // Helm's required rejects absence and the empty string. It accepts false,
    // which still reaches metadata.name (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    assert_helm_verdicts(
        &execution.abort_predicate(),
        &[
            (json!({"experimental": true}), true),
            (json!({"nameOverride": ""}), true),
            (json!({"nameOverride": "a: b"}), true),
            (json!({"nameOverride": false}), false),
        ],
    )?;
    for (experimental, expected) in [(true, "Alpha"), (false, "Stable")] {
        let values = json!({"experimental": experimental, "nameOverride": "NAME"});
        sim_assert_eq!(
            have: rendered_scalars(&execution, &values, &["kind"])?,
            want: vec![expected],
            "values={values}",
        );
    }
    Ok(())
}

/// The release namespace owns the default slot when the override is falsy.
#[test]
fn unresolved_default_tail_lowers_under_the_prior_falsiness() -> eyre::Result<()> {
    let source = indoc! {r"
        ns: {{ default .Release.Namespace .Values.namespaceOverride }}
    "};

    // Helm emits the release namespace for a missing or falsy override. The
    // environment value owns the same slot without a Values origin
    // (transfer/semantics-table.md).
    let execution = execute_fragment(source);
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let contract =
        crate::fragment_eval::project_execution_at_offset(source, None, 0, &db, &execution)
            .finalize();
    for (values, override_selected) in [
        (json!({"namespaceOverride": "chosen"}), true),
        (json!({}), false),
        (json!({"namespaceOverride": ""}), false),
        (json!({"namespaceOverride": 0}), false),
    ] {
        sim_assert_eq!(have: rendered_keys(&execution, &values)?, want: vec!["ns".to_owned()], "values={values}");
        let mut sources = BTreeSet::new();
        for usage in contract
            .uses()
            .iter()
            .filter(|usage| usage.path.0 == ["ns"])
        {
            if predicate_holds(&dnf_predicate(&usage.condition), &values)? {
                sources.insert(usage.source_expr.encode());
            }
        }
        let expected = override_selected
            .then(|| "namespaceOverride".to_owned())
            .into_iter()
            .collect::<BTreeSet<_>>();
        sim_assert_eq!(have: sources, want: expected, "values={values}");
    }
    assert_helm_verdicts(
        &execution.abort_predicate(),
        &[(json!({"namespaceOverride": "a: b"}), true)],
    )
}

/// Helm picks the first nonempty value, including in repeated or nested chains.
#[test]
fn default_chain_arms_follow_the_selection_order() -> eyre::Result<()> {
    for (source, when_empty, when_b) in [
        ("result: {{ default .Values.b .Values.a }}", "", "B"),
        (r#"result: {{ default "lit" .Values.a }}"#, "lit", "lit"),
        (
            "result: {{ .Values.a | default .Values.b | default .Values.a }}",
            "",
            "B",
        ),
        (
            "result: {{ default .Values.c (default .Values.b .Values.a) }}",
            "C",
            "B",
        ),
    ] {
        let execution = execute_fragment(source);
        for (a, b, expected) in [("A", "B", "A"), ("", "B", when_b), ("", "", when_empty)] {
            let values = json!({"a": a, "b": b, "c": "C"});
            sim_assert_eq!(
                have: rendered_scalars(&execution, &values, &["result"])?,
                want: vec![expected],
                "source={source}; values={values}",
            );
        }
    }
    assert_bound_default_selections()
}

fn assert_bound_default_selections() -> eyre::Result<()> {
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (expression, expected) in [
        (
            "default .Values.b .Values.a",
            [json!("A"), json!("B"), Value::Null],
        ),
        (
            "default .Release.Name .Values.a",
            [json!("A"), json!("gap-k"), json!("gap-k")],
        ),
        (
            r#"default "lit" .Values.a"#,
            [json!("A"), json!("lit"), json!("lit")],
        ),
        (
            "default .Values.a .Release.Name",
            [json!("gap-k"), json!("gap-k"), json!("gap-k")],
        ),
        (
            ".Values.a | default .Values.b | default .Values.a",
            [json!("A"), json!("B"), Value::Null],
        ),
        (
            "default .Values.c (default .Values.b .Values.a)",
            [json!("A"), json!("B"), json!("C")],
        ),
        (
            ".Values.a | toString | default .Values.b",
            [json!("A"), json!("B"), Value::Null],
        ),
        (
            r#"printf "%s" .Values.a | default .Release.Name"#,
            [json!("A"), json!("gap-k"), json!("gap-k")],
        ),
        (
            ".Values.a | lower | default .Release.Name",
            [json!("a"), json!("gap-k"), json!("gap-k")],
        ),
        (
            r#"default (dict "k" "v") .Values.a | toJson"#,
            [json!("A"), json!({"k": "v"}), json!({"k": "v"})],
        ),
        (
            ".Values.a | default .Release.Name | default .Values.b",
            [json!("A"), json!("gap-k"), json!("gap-k")],
        ),
    ] {
        let source = format!("result: {{{{ {expression} }}}}");
        for ((a, b), expected) in [("A", "B"), ("", "B"), ("", "")].into_iter().zip(expected) {
            let values = format!(r#"(dict "a" {a:?} "b" {b:?} "c" "C")"#);
            let case = format!("{expression} with a={a:?}, b={b:?}");
            let actual = render_bound_yaml(&source, &DefineIndex::new(), &values)
                .map_err(|error| error.to_string());
            have.push((case.clone(), actual));
            want.push((case, Ok(json!({"result": expected}))));
        }
    }
    sim_assert_eq!(have: have, want: want);
    let precision_middle = r#".Values.a | default (printf "%.0s" .Values.b) | default .Values.c"#;
    let source = format!("result: {{{{ {precision_middle} }}}}");
    sim_assert_eq!(
        have: render_bound_yaml(&source, &DefineIndex::new(), r#"(dict "a" "A" "b" "B" "c" "C")"#)?,
        want: json!({"result": "A"}),
    );

    // The formatter's precision syntax leaves an opaque spelling.
    // The known selection must still reach C for either spelling of b's input.
    for b in ["B", ""] {
        let prefix = format!(
            r#"{{{{ $_ := set .Values "a" "" }}}}{{{{ $_ := set .Values "b" {b:?} }}}}{{{{ $_ := set .Values "c" "C" }}}}"#
        );
        sim_assert_eq!(
            have: observe_literals(&prefix, precision_middle),
            want: BTreeSet::from([GuardValue::string("C")]),
            "b={b:?}",
        );
    }

    sim_assert_eq!(
        have: render_bound_yaml(
            "result: {{ .Values.a | toString | default .Values.b | toJson }}",
            &DefineIndex::new(),
            r#"(dict "a" false "b" "B")"#,
        )?,
        want: json!({"result": "false"}),
    );
    Ok(())
}

/// A control bracket inside a block scalar renders nothing of its own,
/// compact or spaced: the `else if` condition is evaluated only when the
/// `if` failed (Helm 4.2.3: `flag=true` renders `a` without consulting `y`;
/// `flag=false` renders `other` exactly when `toYaml .Values.y` is `a`), so
/// `y` is read under `not(flag)` alone and never as block content.
#[test]
fn compact_else_if_bracket_in_a_block_scalar_reads_only_its_condition() -> eyre::Result<()> {
    let source = indoc! {r#"
        data:
        {{- if .Values.flag }}
          key: |-
            a{{else if eq (toYaml .Values.y) "a"}}
          key: other{{end}}
    "#};
    let execution = execute_fragment(source);
    let reads = execution.reads();
    for (flag, y, expected) in [
        (true, "a", json!({"data": {"key": "a"}})),
        (true, "b", json!({"data": {"key": "a"}})),
        (false, "a", json!({"data": {"key": "other"}})),
        (false, "b", json!({"data": null})),
    ] {
        let values = json!({"flag": flag, "y": y});
        sim_assert_eq!(
            have: render_bound_yaml(source, &DefineIndex::new(), &format!(r#"(dict "flag" {flag} "y" {y:?})"#))?,
            want: expected,
            "values={values}",
        );
        let mut paths = BTreeSet::new();
        for read in &reads {
            if predicate_holds(&dnf_predicate(&read.condition), &values)? {
                paths.insert(read.values_path.encode());
            }
        }
        let expected = if flag {
            &["flag"][..]
        } else {
            &["flag", "y"][..]
        };
        sim_assert_eq!(have: paths.into_iter().collect::<Vec<_>>(), want: expected, "flag={flag}");
    }
    Ok(())
}
