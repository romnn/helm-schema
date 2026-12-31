//! Discriminating laws for the R3b target architecture (ADR 0072, ADR 0073 step 1).
//!
//! Each law is a chart and a set of coalesced values documents with the
//! verdict real Helm 4.2.3 gives them (`helm template --kube-version 1.29.0`,
//! confirmed by the pinned helmsweep driver). The receipts (chart, user values
//! file, Helm output) are kept per law under the step-1 lane's
//! `transfer/receipts/<law>/`, and for the laws marked step 4a under the step-4
//! lane's `transfer/receipts/<law>/`. Documents are the values Helm validates: the
//! user file coalesced over the chart defaults, with null deletion of declared
//! keys and globals copied into each dependency instance.
//!
//! A law split into `accepts` and `rejects` separates the false-rejection
//! guard from the false-acceptance closure. A law the current line fails is
//! ignored with the ADR 0073 step and ADR 0072 invariant that must turn it
//! green.

use std::fmt::Write as _;

use color_eyre::eyre::{self, OptionExt as _};
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use vfs::VfsPath;

use test_util::prelude::sim_assert_eq;

const CHART: &str = indoc! {"
    apiVersion: v2
    name: law
    version: 0.1.0
"};

const CONFIG_MAP: &str = indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: law
"};

/// The final schema for a chart whose files are given relative to its root.
///
/// Declared defaults only annotate, so every verdict comes from template and
/// Helm semantics rather than authoring policy (ADR 0043).
pub(super) fn law_schema(files: &[(&str, &str)]) -> eyre::Result<Value> {
    law_schema_with_archives(files, &[])
}

/// [`law_schema`] with packaged dependencies: each archive is a chart directory's files, written
/// as a gzipped tarball at its path (for example `charts/lib-0.1.0.tgz`).
fn law_schema_with_archives(
    files: &[(&str, &str)],
    archives: &[(&str, &[(&str, &str)])],
) -> eyre::Result<Value> {
    let archives: Vec<(&str, ArchiveEntries<'_>)> = archives
        .iter()
        .map(|(archive, entries)| {
            let entries = entries
                .iter()
                .map(|(name, source)| (name.as_bytes(), *source))
                .collect();
            (*archive, entries)
        })
        .collect();
    law_schema_with_byte_archives(files, &archives)
}

/// A packaged chart's entries: raw tar names and their sources.
type ArchiveEntries<'a> = Vec<(&'a [u8], &'a str)>;

/// [`law_schema_with_archives`] whose entry names are raw bytes, as a tarball may hold them.
fn law_schema_with_byte_archives(
    files: &[(&str, &str)],
    archives: &[(&str, ArchiveEntries<'_>)],
) -> eyre::Result<Value> {
    chart_law_schema(files, archives, false)
}

/// [`law_schema`] with the chart's test templates kept, as Helm renders without `--skip-tests`.
fn law_schema_with_tests(files: &[(&str, &str)]) -> eyre::Result<Value> {
    chart_law_schema(files, &[], true)
}

/// The final schema for a chart, its packaged dependencies, and whether `templates/tests/**`
/// is part of the render (ADR 0052: `--exclude-tests` removes it from the render and from the
/// definitions, as Helm's adjudication does by removing the directory).
fn chart_law_schema(
    files: &[(&str, &str)],
    archives: &[(&str, ArchiveEntries<'_>)],
    include_tests: bool,
) -> eyre::Result<Value> {
    use std::io::Write as _;

    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    for (path, source) in files {
        test_util::write(&chart_dir.join(path)?, source)?;
    }
    for (archive, entries) in archives {
        let mut bytes = Vec::new();
        {
            let encoder = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            for (name, source) in entries {
                let mut header = tar::Header::new_gnu();
                let field = &mut header.as_old_mut().name;
                field
                    .get_mut(..name.len())
                    .ok_or_eyre("an entry name fits the tar header")?
                    .copy_from_slice(name);
                header.set_size(u64::try_from(source.len())?);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_cksum();
                builder.append(&header, std::io::Cursor::new(source.as_bytes()))?;
            }
            builder.into_inner()?.finish()?;
        }
        let path = chart_dir.join(archive)?;
        path.parent().create_dir_all()?;
        path.create_file()?.write_all(&bytes)?;
    }
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring: crate::generation::AuthoringPolicy {
            declared_types: crate::generation::DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: crate::provider::ProviderOptions {
            disable_k8s_schemas: true,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            ..Default::default()
        },
    });
    Ok(session.emit(crate::output::EmitRequest {
        reference_policy: crate::output::ReferencePolicy::SelfContained,
        output: crate::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: crate::output::DefinitionNames::Source,
        },
    })?)
}

/// A single-template chart: its defaults, the template's parts in order, and
/// an optional helper file.
pub(super) fn template_law_schema(
    values: &str,
    template: &[&str],
    helpers: &str,
) -> eyre::Result<Value> {
    let template = template.concat();
    let mut files = vec![
        ("Chart.yaml", CHART),
        ("values.yaml", values),
        ("templates/cm.yaml", template.as_str()),
    ];
    if !helpers.is_empty() {
        files.push(("templates/_helpers.tpl", helpers));
    }
    law_schema(&files)
}

/// Compares the schema's verdict on each coalesced document with Helm's.
fn assert_helm_verdicts(
    schema: &Value,
    cells: &[(&str, Value)],
    helm_renders: bool,
) -> eyre::Result<()> {
    let validator = jsonschema::validator_for(schema)?;
    let have = cells
        .iter()
        .map(|(label, document)| (*label, validator.is_valid(document)))
        .collect::<Vec<_>>();
    let want = cells
        .iter()
        .map(|(label, _)| (*label, helm_renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

fn assumption_join_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            enabled: false
            program: ""
            after: "x"
        "#},
        &[
            "{{- if .Values.enabled }}{{ tpl .Values.program $ }}{{ end }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  after: {{ upper .Values.after | quote }}
            "},
        ],
        "",
    )
}

/// (a) A `tpl` program under a branch may write a value a later typed use
/// reads: the assumption "the program writes nothing" survives the join only
/// on the arm that ran it (Sol finding 1).
#[test]
fn assumption_join_accepts_documents_a_conditional_program_repairs() -> eyre::Result<()> {
    assert_helm_verdicts(
        &assumption_join_schema()?,
        &[
            (
                "a1: enabled, the program sets after to a string",
                json!({
                    "enabled": true,
                    "program": r#"{{ $_ := set .Values "after" "ok" }}"#,
                    "after": 7
                }),
            ),
            (
                "a4: disabled, string after",
                json!({ "enabled": false, "program": "", "after": "y" }),
            ),
        ],
        true,
    )
}

/// (a) With the branch not taken no program runs, so the typed use reads the
/// input: validity joins as `(enabled ∧ write_free) ∨ ¬enabled`.
#[test]
fn assumption_join_rejects_the_untaken_branch_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &assumption_join_schema()?,
        &[(
            "a2: disabled, integer after",
            json!({ "enabled": false, "program": "", "after": 7 }),
        )],
        false,
    )
}

fn live_alias_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            payload:
              x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $alias := .Values.payload }}
                {{- $_ := set $alias "x" "ok" }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper .Values.payload.x | quote }}
            "},
        ],
        "",
    )
}

/// (b) A live alias written by `set` is what a later read sees.
#[test]
fn live_alias_write_accepts_an_overwritten_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &live_alias_schema()?,
        &[(
            "b1: integer x is overwritten",
            json!({ "payload": { "x": 7 } }),
        )],
        true,
    )
}

/// (b) `set` demands a map receiver.
#[test]
fn live_alias_write_rejects_a_scalar_receiver() -> eyre::Result<()> {
    assert_helm_verdicts(
        &live_alias_schema()?,
        &[("b2: set on a string aborts", json!({ "payload": "s" }))],
        false,
    )
}

const PAYLOAD_DEFAULTS: &str = indoc! {r#"
    payload:
      x: "a"
"#};

fn snapshot_before_write_schema() -> eyre::Result<Value> {
    template_law_schema(
        PAYLOAD_DEFAULTS,
        &[
            indoc! {r#"
                {{- $alias := .Values.payload }}
                {{- $saved := toYaml $alias }}
                {{- $_ := set $alias "x" "ok" }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  live: {{ upper .Values.payload.x | quote }}
                  snap: {{ upper (fromYaml $saved).x | quote }}
            "},
        ],
        "",
    )
}

/// (b) A serialization taken before a write keeps the input it read.
#[test]
fn serialization_before_a_write_accepts_a_string_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &snapshot_before_write_schema()?,
        &[("b3: string x", json!({ "payload": { "x": "b" } }))],
        true,
    )
}

/// (b) The snapshot, decoded later, still demands a string of the input.
#[test]
fn serialization_before_a_write_rejects_the_snapshotted_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &snapshot_before_write_schema()?,
        &[(
            "b4: integer x reaches the snapshot",
            json!({ "payload": { "x": 7 } }),
        )],
        false,
    )
}

/// (b) A serialization taken after the write sees the written string.
#[test]
fn serialization_after_a_write_accepts_an_overwritten_input() -> eyre::Result<()> {
    let schema = template_law_schema(
        PAYLOAD_DEFAULTS,
        &[
            indoc! {r#"
                {{- $alias := .Values.payload }}
                {{- $_ := set $alias "x" "ok" }}
                {{- $saved := toYaml $alias }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  snap: {{ upper (fromYaml $saved).x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "b5: integer x is overwritten before serialization",
            json!({ "payload": { "x": 7 } }),
        )],
        true,
    )
}

fn merge_destination_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            dst: {}
            src:
              x: "a"
        "#},
        &[
            "{{- $_ := merge .Values.dst .Values.src }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper .Values.dst.x | quote }}
            "},
        ],
        "",
    )
}

/// (b) `merge` mutates its destination; the destination's own members win.
#[test]
fn merge_destination_accepts_documents_whose_merged_member_is_a_string() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_destination_schema()?,
        &[
            (
                "b6: source supplies a string",
                json!({ "dst": {}, "src": { "x": "a" } }),
            ),
            (
                "b7: destination string wins over an integer source",
                json!({ "dst": { "x": "b" }, "src": { "x": 7 } }),
            ),
        ],
        true,
    )
}

/// (b) Which operand the merged member comes from decides the demand.
#[test]
fn merge_destination_rejects_an_integer_merged_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_destination_schema()?,
        &[
            (
                "b8: source supplies an integer",
                json!({ "dst": {}, "src": { "x": 7 } }),
            ),
            (
                "b9: destination integer wins",
                json!({ "dst": { "x": 7 }, "src": { "x": "a" } }),
            ),
        ],
        false,
    )
}

fn nested_copy_schema(copy: &str) -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            a:
              inner:
                x: "a"
        "#},
        &[
            "{{- $m := ",
            copy,
            " }}\n",
            "{{- $_ := set $m.inner \"x\" \"ok\" }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper .Values.a.inner.x | quote }}
            "},
        ],
        "",
    )
}

/// (b) `merge` into a fresh map keeps nested maps aliased to the input.
#[test]
fn merge_keeps_nested_aliases_live() -> eyre::Result<()> {
    assert_helm_verdicts(
        &nested_copy_schema("merge (dict) .Values.a")?,
        &[(
            "b10: the write through the merged copy reaches the input",
            json!({ "a": { "inner": { "x": 7 } } }),
        )],
        true,
    )
}

/// (b) `deepCopy` separates the copy; the input's own string is accepted.
#[test]
fn deep_copy_accepts_a_string_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &nested_copy_schema("deepCopy .Values.a")?,
        &[("b11: string x", json!({ "a": { "inner": { "x": "b" } } }))],
        true,
    )
}

/// (b) The write to the deep copy does not repair the input.
#[test]
fn deep_copy_rejects_an_integer_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &nested_copy_schema("deepCopy .Values.a")?,
        &[(
            "b12: the copy's write does not reach the input",
            json!({ "a": { "inner": { "x": 7 } } }),
        )],
        false,
    )
}

fn merge_nested_alias_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            dst:
              inner: {}
            src:
              inner:
                x: "a"
        "#},
        &[
            indoc! {r"
                {{- $alias := .Values.dst.inner }}
                {{- $_ := merge .Values.dst .Values.src }}
            "},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $alias.x | quote }}
            "},
        ],
        "",
    )
}

/// (b, step 4a) `merge` recurses into the destination's own nested map, so an alias taken
/// before the merge sees the merged member (receipts `m_nested_alias`).
#[test]
fn merge_writes_reach_an_earlier_nested_alias() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_nested_alias_schema()?,
        &[(
            "m1: the source string reaches the alias",
            json!({ "dst": { "inner": {} }, "src": { "inner": { "x": "b" } } }),
        )],
        true,
    )
}

/// (b, step 4a) The alias reads the merged integer, or the destination's own integer.
#[test]
fn merge_writes_reject_an_integer_through_an_earlier_nested_alias() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_nested_alias_schema()?,
        &[
            (
                "m2: the source integer reaches the alias",
                json!({ "dst": { "inner": {} }, "src": { "inner": { "x": 7 } } }),
            ),
            (
                "m3: the destination integer is kept",
                json!({ "dst": { "inner": { "x": 7 } }, "src": { "inner": { "x": "a" } } }),
            ),
        ],
        false,
    )
}

fn merge_source_alias_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            dst: {}
            src:
              inner:
                x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $_ := merge .Values.dst .Values.src }}
                {{- $_ := set .Values.src.inner "x" "ok" }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper .Values.dst.inner.x | quote }}
            "},
        ],
        "",
    )
}

/// (b, step 4a) A source map the destination lacks is assigned by reference: a later write
/// through the source reaches the destination (receipts `m_source_alias`).
#[test]
fn merge_assigns_a_missing_member_map_by_reference() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_source_alias_schema()?,
        &[(
            "m4: the source integer is overwritten through the alias",
            json!({ "dst": {}, "src": { "inner": { "x": 7 } } }),
        )],
        true,
    )
}

/// (b, step 4a) A destination map of its own is merged into, not replaced by the source.
#[test]
fn merge_keeps_a_destination_map_of_its_own() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_source_alias_schema()?,
        &[(
            "m5: the destination map keeps its integer",
            json!({ "dst": { "inner": { "x": 7 } }, "src": { "inner": { "x": "a" } } }),
        )],
        false,
    )
}

/// (b, step 4a) `merge` replaces an empty destination member and skips a deleted source
/// member (receipts `m_empty_and_nil`).
#[test]
fn merge_replaces_only_empty_destination_members() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_destination_schema()?,
        &[
            (
                "m6: an integer zero is empty and takes the source string",
                json!({ "dst": { "x": 0 }, "src": { "x": "a" } }),
            ),
            (
                "m9: a deleted source member keeps the destination string",
                json!({ "dst": { "x": "b" }, "src": {} }),
            ),
        ],
        true,
    )
}

/// (b, step 4a) The member `merge` leaves in the destination is the one consumed.
#[test]
fn merge_rejects_the_integer_it_leaves_in_the_destination() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_destination_schema()?,
        &[
            (
                "m7: an empty string takes the source integer",
                json!({ "dst": { "x": "" }, "src": { "x": 7 } }),
            ),
            (
                "m8: a deleted source member keeps the destination integer",
                json!({ "dst": { "x": 7 }, "src": {} }),
            ),
        ],
        false,
    )
}

fn merge_overwrite_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            dst: {}
            src:
              x: "a"
        "#},
        &[
            "{{- $_ := mergeOverwrite .Values.dst .Values.src }}\n",
            CONFIG_MAP,
            indoc! {r#"
                data:
                  x: {{ upper (default "d" .Values.dst.x) | quote }}
            "#},
        ],
        "",
    )
}

/// (b, step 4a) `mergeOverwrite` writes every present source member, empty ones too
/// (receipts `m_overwrite`).
#[test]
fn merge_overwrite_accepts_documents_whose_source_replaces_an_integer() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_overwrite_schema()?,
        &[
            (
                "o2: the source string replaces the integer",
                json!({ "dst": { "x": 7 }, "src": { "x": "a" } }),
            ),
            (
                "o3: the empty source string replaces the integer",
                json!({ "dst": { "x": 7 }, "src": { "x": "" } }),
            ),
        ],
        true,
    )
}

/// (b, step 4a) An overwriting source integer, or a deleted source member, leaves an integer.
#[test]
fn merge_overwrite_rejects_the_integer_it_leaves() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merge_overwrite_schema()?,
        &[
            (
                "o1: the source integer overwrites the string",
                json!({ "dst": { "x": "b" }, "src": { "x": 7 } }),
            ),
            (
                "o4: a deleted source member keeps the integer",
                json!({ "dst": { "x": 7 }, "src": {} }),
            ),
        ],
        false,
    )
}

fn copy_occurrences_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            a:
              inner:
                x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $one := deepCopy .Values.a }}
                {{- $two := deepCopy .Values.a }}
                {{- $_ := set $one.inner "x" "ok" }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $two.inner.x | quote }}
            "},
        ],
        "",
    )
}

/// (b, step 4a) Each `deepCopy` is separate: one copy's write does not reach another
/// (receipts `c_copy_occurrences`).
#[test]
fn deep_copies_are_separate_per_occurrence() -> eyre::Result<()> {
    assert_helm_verdicts(
        &copy_occurrences_schema()?,
        &[("c1: string x", json!({ "a": { "inner": { "x": "b" } } }))],
        true,
    )
}

/// (b, step 4a) The second copy still reads the input's integer.
#[test]
fn deep_copies_reject_an_integer_another_copy_overwrote() -> eyre::Result<()> {
    assert_helm_verdicts(
        &copy_occurrences_schema()?,
        &[(
            "c2: the other copy's write does not repair the input",
            json!({ "a": { "inner": { "x": 7 } } }),
        )],
        false,
    )
}

fn break_limited_schema() -> eyre::Result<Value> {
    template_law_schema(
        "items: []\n",
        &[
            "{{- range .Values.items }}{{ $_ := required \"name\" .name }}{{ break }}{{ end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (c) A consumer before `break` runs for the first member only.
#[test]
fn break_limited_consumption_accepts_later_members_without_the_field() -> eyre::Result<()> {
    assert_helm_verdicts(
        &break_limited_schema()?,
        &[
            (
                "c1: first named, second empty",
                json!({ "items": [{ "name": "ok" }, {}] }),
            ),
            ("c3: no members", json!({ "items": [] })),
        ],
        true,
    )
}

/// (c) The first member is still consumed.
#[test]
fn break_limited_consumption_rejects_an_unnamed_first_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &break_limited_schema()?,
        &[("c2: first member empty", json!({ "items": [{}] }))],
        false,
    )
}

fn range_else_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            items: []
            fallback: "f"
        "#},
        &[
            "{{- range .Values.items }}{{ $_ := upper . }}{{ else }}{{ $_ := upper $.Values.fallback }}{{ end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (d) The `else` arm of a range runs only on zero iterations.
#[test]
fn zero_iteration_arm_accepts_any_fallback_when_members_exist() -> eyre::Result<()> {
    assert_helm_verdicts(
        &range_else_schema()?,
        &[(
            "d1: members exist, integer fallback",
            json!({ "items": ["a"], "fallback": 7 }),
        )],
        true,
    )
}

/// (d) Zero iterations consume the fallback; members are consumed as strings.
#[test]
fn zero_iteration_arm_rejects_its_input_and_typed_members() -> eyre::Result<()> {
    assert_helm_verdicts(
        &range_else_schema()?,
        &[
            (
                "d2: no members, integer fallback",
                json!({ "items": [], "fallback": 7 }),
            ),
            (
                "d3: integer member",
                json!({ "items": [7], "fallback": "f" }),
            ),
        ],
        false,
    )
}

/// (d) Map ranges iterate in sorted key order, so `break` after the first
/// consumes only the smallest key's value.
#[test]
fn map_range_break_consumes_only_the_first_sorted_key() -> eyre::Result<()> {
    let schema = template_law_schema(
        "m: {}\n",
        &[
            "{{- range $k, $v := .Values.m }}{{ $_ := upper $v }}{{ break }}{{ end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "d4: first key string, later key integer",
            json!({ "m": { "a": "x", "b": 7 } }),
        )],
        true,
    )
}

fn continue_schema() -> eyre::Result<Value> {
    template_law_schema(
        "items: []\n",
        &[
            "{{- range $i, $v := .Values.items }}{{ if eq $i 0 }}{{ continue }}{{ end }}{{ $_ := upper $v }}{{ end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (d) `continue` skips the consumer for the member it fires on.
#[test]
fn continue_skips_the_consumer_for_the_first_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &continue_schema()?,
        &[(
            "d6: integer first member, string rest",
            json!({ "items": [7, "a"] }),
        )],
        true,
    )
}

/// (d) Members after the skipped one are consumed.
#[test]
#[ignore = "target: ADR 0073 step 6 (ADR 0072 §6: index binder and continue states)"]
fn continue_rejects_a_later_integer_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &continue_schema()?,
        &[("d7: integer second member", json!({ "items": ["a", 7] }))],
        false,
    )
}

fn child_global_schema() -> eyre::Result<Value> {
    let parent_template = [
        CONFIG_MAP,
        indoc! {"
            data:
              k: v
        "},
    ]
    .concat();
    law_schema(&[
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
                dependencies:
                  - name: child
                    version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc! {r#"
                global:
                  shared: "p"
            "#},
        ),
        ("templates/cm.yaml", &parent_template),
        (
            "charts/child/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: child
                version: 0.1.0
            "},
        ),
        (
            "charts/child/values.yaml",
            indoc! {r#"
                global:
                  childOnly: "c"
            "#},
        ),
        (
            "charts/child/templates/cm.yaml",
            indoc! {"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: child
                data:
                  shared: {{ upper .Values.global.shared | quote }}
                  childOnly: {{ upper .Values.global.childOnly | quote }}
            "},
        ),
    ])
}

/// (e) Child globals are the parent's globals merged over the child's own:
/// a child-only member survives when the parent does not set it.
#[test]
fn child_global_fallback_member_survives_parent_globals() -> eyre::Result<()> {
    assert_helm_verdicts(
        &child_global_schema()?,
        &[(
            "e1: defaults; childOnly comes from the child",
            json!({
                "global": { "shared": "p" },
                "child": { "global": { "shared": "p", "childOnly": "c" } }
            }),
        )],
        true,
    )
}

/// (e) A parent global overrides the child's member; a child-local override
/// reaches only the child.
#[test]
fn child_global_rejects_integer_members_from_either_owner() -> eyre::Result<()> {
    assert_helm_verdicts(
        &child_global_schema()?,
        &[
            (
                "e2: root global childOnly integer",
                json!({
                    "global": { "shared": "p", "childOnly": 7 },
                    "child": { "global": { "shared": "p", "childOnly": 7 } }
                }),
            ),
            (
                "e3: child-local childOnly integer",
                json!({
                    "global": { "shared": "p" },
                    "child": { "global": { "shared": "p", "childOnly": 7 } }
                }),
            ),
            (
                "e4: root global shared integer",
                json!({
                    "global": { "shared": 7 },
                    "child": { "global": { "shared": 7, "childOnly": "c" } }
                }),
            ),
        ],
        false,
    )
}

const PERMISSIVE_LOCAL: &str = r#"{{- define "local" -}}{{ toString .Values.x }}{{- end -}}"#;

fn tpl_define_schema(program: &str) -> eyre::Result<Value> {
    template_law_schema(
        "x: \"a\"\n",
        &[
            CONFIG_MAP,
            "data:\n",
            "  a: {{ tpl `",
            program,
            "` $ | quote }}\n",
            "  b: {{ include \"local\" . | quote }}\n",
        ],
        PERMISSIVE_LOCAL,
    )
}

const STRICT_LOCAL: &str = r#"{{- define "local" -}}{{ upper .Values.x }}{{- end -}}"#;

/// (f) A define introduced inside a `tpl` string is resolved by `include`
/// within that invocation's cloned namespace.
#[test]
fn tpl_define_accepts_a_string_input() -> eyre::Result<()> {
    let program = [STRICT_LOCAL, r#"{{ include "local" . }}"#].concat();
    assert_helm_verdicts(
        &tpl_define_schema(&program)?,
        &[("f1: string x", json!({ "x": "b" }))],
        true,
    )
}

/// (f) The `include` inside the program runs the program's own define.
#[test]
fn tpl_define_is_resolved_by_include_in_its_invocation() -> eyre::Result<()> {
    let program = [STRICT_LOCAL, r#"{{ include "local" . }}"#].concat();
    assert_helm_verdicts(
        &tpl_define_schema(&program)?,
        &[("f2: the tpl-local define consumes x", json!({ "x": 7 }))],
        false,
    )
}

/// (f) The clone is discarded: the chart's define stays in force afterwards.
#[test]
fn tpl_define_does_not_leak_out_of_its_invocation() -> eyre::Result<()> {
    assert_helm_verdicts(
        &tpl_define_schema(STRICT_LOCAL)?,
        &[("f3: the outer include stays permissive", json!({ "x": 7 }))],
        true,
    )
}

fn from_yaml_schema() -> eyre::Result<Value> {
    template_law_schema(
        "raw: \"a: 1\"\n",
        &[
            "{{- $decoded := fromYaml .Values.raw }}\n",
            CONFIG_MAP,
            "data:\n",
            "  decoded: {{ $decoded | toJson | quote }}\n",
        ],
        "",
    )
}

/// (g) `fromYaml` on malformed text returns a map holding `Error`; it does not
/// abort like manifest decoding.
#[test]
fn from_yaml_error_map_does_not_abort() -> eyre::Result<()> {
    assert_helm_verdicts(
        &from_yaml_schema()?,
        &[
            ("g1: malformed YAML", json!({ "raw": "a: [" })),
            ("g2: a sequence, not a map", json!({ "raw": "- a" })),
        ],
        true,
    )
}

/// (g) `fromYaml` takes a string.
#[test]
fn from_yaml_rejects_a_non_string_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &from_yaml_schema()?,
        &[("g3: integer raw", json!({ "raw": 7 }))],
        false,
    )
}

fn missing_versus_null_schema() -> eyre::Result<Value> {
    template_law_schema(
        "x: \"d\"\n",
        &[
            indoc! {r#"
                {{- if hasKey .Values "opt" }}{{ $_ := required "opt" .Values.opt }}{{ end }}
                {{- $_ := upper .Values.x }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )
}

/// (h) An undeclared key is either missing or present; only a present key is
/// consumed.
#[test]
fn missing_key_is_not_consumed() -> eyre::Result<()> {
    assert_helm_verdicts(
        &missing_versus_null_schema()?,
        &[
            ("h1: defaults", json!({ "x": "d" })),
            ("h4: present string", json!({ "x": "d", "opt": "v" })),
        ],
        true,
    )
}

/// (h) An undeclared null survives coalescing and is present.
#[test]
fn undeclared_null_is_present_and_consumed() -> eyre::Result<()> {
    assert_helm_verdicts(
        &missing_versus_null_schema()?,
        &[
            (
                "h2: undeclared null is present",
                json!({ "x": "d", "opt": null }),
            ),
            ("h5: present empty string", json!({ "x": "d", "opt": "" })),
        ],
        false,
    )
}

/// (h) A declared key set to null is deleted, so its consumer sees a missing
/// value and aborts.
#[test]
fn deleted_declared_default_is_missing() -> eyre::Result<()> {
    assert_helm_verdicts(
        &missing_versus_null_schema()?,
        &[("h3: declared null is deleted", json!({}))],
        false,
    )
}

/// (i) Two calls of a helper that reads randomness are distinct executions.
#[test]
fn helper_calls_with_randomness_are_not_merged() -> eyre::Result<()> {
    let schema = template_law_schema(
        "z: \"s\"\n",
        &[
            "{{- if eq (include \"r\" .) (include \"r\" .) }}{{ $_ := upper .Values.z }}{{ end }}\n",
            CONFIG_MAP,
        ],
        r#"{{- define "r" -}}{{ randAlphaNum 16 }}{{- end -}}"#,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("i1: the equal-results branch never runs", json!({ "z": 7 }))],
        true,
    )
}

fn namespace_memo_schema() -> eyre::Result<Value> {
    template_law_schema(
        "w: \"s\"\n",
        &[
            CONFIG_MAP,
            "data:\n",
            "  a: {{ include \"h\" . | quote }}\n",
            "  b: {{ tpl `{{- define \"h\" -}}{{ upper .Values.w }}{{- end -}}{{ include \"h\" . }}` $ | quote }}\n",
        ],
        r#"{{- define "h" -}}{{ toString .Values.w }}{{- end -}}"#,
    )
}

/// (i) The same helper name and argument resolve differently inside a `tpl`
/// clone that redefines it.
#[test]
fn helper_calls_in_different_namespaces_accept_a_string_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &namespace_memo_schema()?,
        &[("i2: string w", json!({ "w": "t" }))],
        true,
    )
}

/// (i) A memo keyed without the namespace would reuse the permissive outer
/// result for the strict inner call.
#[test]
fn helper_calls_in_different_namespaces_are_not_merged() -> eyre::Result<()> {
    assert_helm_verdicts(
        &namespace_memo_schema()?,
        &[("i3: the tpl-local helper consumes w", json!({ "w": 7 }))],
        false,
    )
}

const AFTER_STRING: &str = indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: law
    data:
      after: {{ upper .Values.after | quote }}
"};

/// Step 3 laws: abort survival never guards later facts, analysis validity does (ADR 0072
/// §2–3). Receipts: `transfer/receipts/<chart>/` of the step-3 lane (`helm template
/// --kube-version 1.29.0`, Helm v4.2.3).
fn abort_only_helper_schema() -> eyre::Result<Value> {
    template_law_schema(
        r#"after: "x""#,
        &[r#"{{- include "law.check" . }}"#, "\n", AFTER_STRING],
        indoc! {r#"
            {{- define "law.check" -}}
            {{- if .Capabilities.APIVersions.Has "law.example/v1/Gate" -}}
            {{- fail "law.example/v1 Gate is not supported" -}}
            {{- end -}}
            {{- end -}}
        "#},
    )
}

/// A helper branch whose every exit aborts leaves its other outcome as a survived check: a
/// later typed use applies whatever the opaque capability test answers (receipt helper-branch).
#[test]
fn helper_abort_only_branch_rejects_a_later_typed_input() -> eyre::Result<()> {
    let schema = abort_only_helper_schema()?;
    assert_helm_verdicts(
        &schema,
        &[
            ("r1: integer after", json!({ "after": 7 })),
            ("r2: boolean after", json!({ "after": true })),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("a1: string after", json!({ "after": "y" }))],
        true,
    )
}

/// An abort-only arm of an `if` in the template itself (receipt abort-only-arm).
#[test]
fn abort_only_arm_rejects_a_later_typed_input() -> eyre::Result<()> {
    let schema = template_law_schema(
        r#"after: "x""#,
        &[
            r#"{{- if .Capabilities.APIVersions.Has "law.example/v1/Gate" }}{{ fail "unsupported" }}{{ end }}"#,
            "\n",
            AFTER_STRING,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("r1: integer after", json!({ "after": 7 })),
            ("r2: boolean after", json!({ "after": true })),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("a1: string after", json!({ "after": "y" }))],
        true,
    )
}

/// A conditional `tpl` of a program without template actions writes nothing, so the later
/// typed use applies on both arms (receipt conditional-tpl; RECV2 R-a's `{program: "plain",
/// after: 7}`).
#[test]
fn conditional_action_free_program_keeps_the_later_typed_use() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            enabled: true
            program: "plain"
            after: "x"
        "#},
        &[
            "{{- if .Values.enabled }}# {{ tpl .Values.program $ }}{{ end }}\n",
            AFTER_STRING,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "r1: enabled, plain program, integer after",
                json!({ "enabled": true, "program": "plain", "after": 7 }),
            ),
            (
                "r2: disabled, integer after",
                json!({ "enabled": false, "program": "", "after": 7 }),
            ),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "a1: the program sets after to a string",
                json!({
                    "enabled": true,
                    "program": r#"{{ $_ := set .Values "after" "ok" }}"#,
                    "after": 7
                }),
            ),
            (
                "a2: plain program, string after",
                json!({ "enabled": true, "program": "plain", "after": "y" }),
            ),
        ],
        true,
    )
}

const EXCLUSIVE_PAIRS: usize = 20;

fn exclusive_pairs(overrides: &[(&str, bool)], after: Value) -> Value {
    let mut document = serde_json::Map::new();
    for index in 1..=EXCLUSIVE_PAIRS {
        for side in ["a", "b"] {
            let key = format!("{side}{index}");
            let value = overrides
                .iter()
                .find(|(name, _)| *name == key)
                .is_some_and(|(_, value)| *value);
            document.insert(key, Value::Bool(value));
        }
    }
    document.insert("after".to_owned(), after);
    Value::Object(document)
}

/// Twenty earlier files each abort on one exclusive pair. Every later file runs only on
/// documents that survived all of them, so its typed use carries none of those checks
/// (receipt cross-file).
#[test]
fn cross_file_survival_does_not_guard_a_later_typed_use() -> eyre::Result<()> {
    let mut values = String::from("after: \"x\"\n");
    let mut checks = Vec::new();
    for index in 1..=EXCLUSIVE_PAIRS {
        writeln!(values, "a{index}: false\nb{index}: false")?;
        checks.push((
            format!("templates/check-{index:02}.yaml"),
            format!(
                "{{{{- if and .Values.a{index} .Values.b{index} }}}}{{{{ fail \"a{index} and b{index} are exclusive\" }}}}{{{{ end }}}}\n"
            ),
        ));
    }
    let mut files = vec![
        ("Chart.yaml", CHART),
        ("values.yaml", values.as_str()),
        ("templates/z.yaml", AFTER_STRING),
    ];
    files.extend(
        checks
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str())),
    );
    let schema = law_schema(&files)?;
    assert_helm_verdicts(
        &schema,
        &[
            ("r1: integer after", exclusive_pairs(&[], json!(7))),
            (
                "r2: boolean after",
                exclusive_pairs(&[("a3", true)], json!(true)),
            ),
            (
                "r3: an exclusive pair",
                exclusive_pairs(&[("a3", true), ("b3", true)], json!("y")),
            ),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("a1: string after", exclusive_pairs(&[], json!("y"))),
            (
                "a2: one side of a pair",
                exclusive_pairs(&[("b7", true)], json!("y")),
            ),
        ],
        true,
    )
}

/// Twenty guarded member reads of one host: their union's diagram is exponential in the pair
/// order, and exhausting it never removes a rejection (ADR 0072 §10; receipt budget-union).
#[test]
fn member_reads_under_exclusive_pairs_keep_every_rejection() -> eyre::Result<()> {
    let mut values = String::from(indoc! {r#"
        x:
          port: "v"
    "#});
    let mut template = String::new();
    for index in 1..=EXCLUSIVE_PAIRS {
        writeln!(values, "a{index}: false\nb{index}: false")?;
        writeln!(
            template,
            "{{{{- if and .Values.a{index} .Values.b{index} }}}}{{{{ $_ := .Values.x.port }}}}{{{{ end }}}}"
        )?;
    }
    template.push_str(CONFIG_MAP);
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", values.as_str()),
        ("templates/cm.yaml", template.as_str()),
    ])?;
    let pairs = |overrides: &[(&str, bool)], x: Value| {
        let mut document = exclusive_pairs(overrides, Value::Null);
        if let Value::Object(map) = &mut document {
            map.remove("after");
            map.insert("x".to_owned(), x);
        }
        document
    };
    assert_helm_verdicts(
        &schema,
        &[
            (
                "r1: first pair, string host",
                pairs(&[("a1", true), ("b1", true)], json!("s")),
            ),
            (
                "r2: last pair, integer host",
                pairs(&[("a20", true), ("b20", true)], json!(7)),
            ),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("a1: no pair, string host", pairs(&[], json!("s"))),
            (
                "a2: first pair, map host",
                pairs(&[("a1", true), ("b1", true)], json!({ "port": "v" })),
            ),
        ],
        true,
    )
}

fn merged_guard_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            base:
              gate: {}
              live: false
              x: "a"
            override:
              gate: {}
        "#},
        &[
            "{{- $gate := mergeOverwrite .Values.base.gate .Values.override.gate }}\n",
            CONFIG_MAP,
            indoc! {r"
                data:
                {{- if and (not $gate.enabled) .Values.base.live }}
                  x: {{ upper .Values.base.x | quote }}
                {{- end }}
            "},
        ],
        "",
    )
}

/// (b, step 4a) A guard over a merged member keeps the payload it guards
/// (receipts `g_merged_guard`).
#[test]
fn merged_guard_rejects_the_live_integer_payload() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merged_guard_schema()?,
        &[(
            "g1: a disabled merged gate renders the integer payload",
            json!({
                "base": { "gate": { "enabled": false }, "live": true, "x": 7 },
                "override": { "gate": { "enabled": false } },
            }),
        )],
        false,
    )
}

/// (b, step 4a) The merged gate decides the payload in both directions.
#[test]
fn merged_guard_accepts_dormant_or_valid_payloads() -> eyre::Result<()> {
    assert_helm_verdicts(
        &merged_guard_schema()?,
        &[
            (
                "g2: a string payload renders",
                json!({
                    "base": { "gate": { "enabled": false }, "live": true, "x": "b" },
                    "override": { "gate": { "enabled": false } },
                }),
            ),
            (
                "g3: the override enables the gate, so the payload is dormant",
                json!({
                    "base": { "gate": { "enabled": false }, "live": true, "x": 7 },
                    "override": { "gate": { "enabled": true } },
                }),
            ),
        ],
        true,
    )
}

/// (b, step 4a, Sol 1) A merge recurses into each alternative of a conditional nested map
/// (receipts `s1_select_nested`).
#[test]
fn merge_recurses_into_a_conditionally_set_nested_map() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            choose: false
            x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $d := dict }}
                {{- if .Values.choose }}{{- $_ := set $d "inner" (dict "x" "ok") }}{{- end }}
                {{- $_ := mergeOverwrite $d (dict "inner" (dict "x" .Values.x)) }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $d.inner.x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s1a: the chosen nested map takes the integer",
            json!({ "choose": true, "x": 7 }),
        )],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s1b: the chosen nested map takes the string",
            json!({ "choose": true, "x": "b" }),
        )],
        true,
    )
}

/// (b, step 4a, Sol 2) A map member read from a copy is the copy's own map, which a later write
/// to the source does not reach (receipts `s2_copy_identity`).
#[test]
fn merged_copy_members_do_not_follow_source_writes() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            a:
              inner:
                x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $c := deepCopy .Values.a }}
                {{- $d := merge (dict) $c }}
                {{- $_ := set .Values.a.inner "x" "ok" }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $d.inner.x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s2a: the copy keeps the integer",
            json!({ "a": { "inner": { "x": 7 } } }),
        )],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s2b: the copy keeps the string",
            json!({ "a": { "inner": { "x": "b" } } }),
        )],
        true,
    )
}

/// (b, step 4a, Sol 3) An `unset` may empty a merged map, so its truthiness is not the
/// sources' (receipts `s3_tombstone_truth`).
#[test]
fn unset_merged_map_is_not_assumed_non_empty() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            src:
              x: true
            bad: "s"
        "#},
        &[
            indoc! {r#"
                {{- $m := mergeOverwrite (dict) .Values.src }}
                {{- $_ := unset $m "x" }}
            "#},
            CONFIG_MAP,
            indoc! {r"
                data:
                {{- if $m }}
                  x: {{ upper .Values.bad | quote }}
                {{- else }}
                  x: empty
                {{- end }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s3a: removing the only key renders the else branch",
            json!({ "src": { "x": true }, "bad": 7 }),
        )],
        true,
    )
}

/// (b, step 4a, Sol 4) Past the layer bound only the destination widens; an unrelated map keeps
/// its obligation (receipts `s4_layer_bound`).
#[test]
fn layer_bound_widens_only_the_destination() -> eyre::Result<()> {
    let merges = "{{- $_ := mergeOverwrite $m $.Values.src }}\n".repeat(72);
    let schema = template_law_schema(
        indoc! {r#"
            src: {}
            bad: "s"
        "#},
        &[
            indoc! {r#"
                {{- $u := dict "x" .Values.bad }}
                {{- $m := dict }}
            "#},
            &merges,
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $u.x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s4a: the unrelated integer still aborts",
            json!({ "src": {}, "bad": 7 }),
        )],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s4b: a string renders",
            json!({ "src": { "k": "v" }, "bad": "b" }),
        )],
        true,
    )
}

/// (b, step 4a, Sol r2 1) A copy of a copied map keeps each alternative member as its own copy
/// (receipts `s5_copy_of_copy`).
#[test]
fn copies_of_copies_keep_their_members() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            a:
              inner:
                x: "a"
        "#},
        &[
            indoc! {r#"
                {{- $one := deepCopy .Values.a }}
                {{- $copies := deepCopy (list $one) }}
                {{- $_ := set $one.inner "x" "ok" }}
                {{- $d := merge (dict) (first $copies) }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $d.inner.x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s5a: the second copy keeps the integer",
            json!({ "a": { "inner": { "x": 7 } } }),
        )],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "s5b: the second copy keeps the string",
            json!({ "a": { "inner": { "x": "b" } } }),
        )],
        true,
    )
}

/// (b, step 4a, Sol r2 2) A destination widened past the layer bound still reaches the maps it
/// shares with its sources, so a later write through it is not lost (receipts
/// `s6_bound_alias`).
#[test]
fn bounded_destination_keeps_its_source_aliases() -> eyre::Result<()> {
    let merges = "{{- $_ := mergeOverwrite $d.nested .Values.src }}\n".repeat(72);
    let schema = template_law_schema(
        indoc! {r#"
            src:
              inner: {}
            bad: "s"
        "#},
        &[
            indoc! {r#"
                {{- $alias := .Values.src.inner }}
                {{- $_ := set $alias "x" .Values.bad }}
                {{- $d := dict "nested" (dict) }}
            "#},
            &merges,
            "{{- $_ := mergeOverwrite $d.nested (dict \"inner\" (dict \"x\" \"ok\")) }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  x: {{ upper $alias.x | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "s6a: the shared map is repaired before the integer is read",
                json!({ "src": { "inner": {} }, "bad": 7 }),
            ),
            (
                "s6b: a string renders",
                json!({ "src": { "inner": {} }, "bad": "b" }),
            ),
        ],
        true,
    )
}

/// Eight cross-path nil-receiver aborts whose union is exponential under the path order, then a
/// guarded `fail` that only the executed fold carries: the inexact `has` decision before it keeps
/// its capture approximate. A demand's coverage only marks it redundant, so when the union of the
/// earlier clauses exhausts the group's cone the abort is still folded (ADR 0072 §10; receipts
/// `transfer/frfix-receipts/law-coverage`, Helm 4.2.3 through helmsweep).
fn exhausted_coverage_schema() -> eyre::Result<Value> {
    let mut hosts = String::new();
    for index in 1..=8 {
        writeln!(
            hosts,
            "{{{{- if .Values.a{index:02} }}}}{{{{ $_ := .Values.h{index:02}.field }}}}{{{{ end }}}}"
        )?;
    }
    law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                flag: true
                soft: false
                namespaces: []
                hook:
                  enabled: false
            "},
        ),
        ("templates/hosts.yaml", &hosts),
        (
            "templates/validate.yaml",
            indoc! {r#"
                {{- if .Values.soft }}
                {{- if has .Release.Namespace .Values.namespaces }}
                {{- fail "release namespace is managed" }}
                {{- end }}
                {{- end }}
                {{- if not .Values.flag }}
                {{- if .Values.hook.enabled }}
                {{- fail "hook needs flag" }}
                {{- end }}
                {{- end }}
            "#},
        ),
    ])
}

#[test]
fn exhausted_failure_coverage_accepts_the_documents_helm_renders() -> eyre::Result<()> {
    assert_helm_verdicts(
        &exhausted_coverage_schema()?,
        &[
            (
                "defaults",
                json!({ "flag": true, "soft": false, "namespaces": [], "hook": { "enabled": false } }),
            ),
            (
                "hook with flag",
                json!({ "flag": true, "soft": false, "namespaces": [], "hook": { "enabled": true } }),
            ),
            (
                "no hook without flag",
                json!({ "flag": false, "soft": false, "namespaces": [], "hook": { "enabled": false } }),
            ),
        ],
        true,
    )
}

#[test]
fn exhausted_failure_coverage_still_rejects_the_abort() -> eyre::Result<()> {
    assert_helm_verdicts(
        &exhausted_coverage_schema()?,
        &[(
            "hook without flag",
            json!({ "flag": false, "soft": false, "namespaces": [], "hook": { "enabled": true } }),
        )],
        false,
    )
}

#[test]
fn kyverno_readiness_requires_a_string_image_tag() -> eyre::Result<()> {
    let testdata = test_util::workspace_testdata();
    let chart_dir = testdata.join("charts/kyverno");
    let bundle = testdata.join("provider-bundle");
    let crds = bundle.join("crds-catalog-cache");
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: VfsPath::new(vfs::PhysicalFS::new(&chart_dir)).into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring: crate::generation::AuthoringPolicy::default(),
        provider: crate::provider::ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_owned()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(crds.clone()),
            crd_override_dir: Some(crds),
            allow_net: false,
            ..Default::default()
        },
    });
    let mut schema = session.emit(crate::output::EmitRequest {
        reference_policy: crate::output::ReferencePolicy::SelfContained,
        output: crate::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: crate::output::DefinitionNames::Source,
        },
    })?;
    // Isolate the render demand from the compatibility hint, which rejects the controls too.
    let enabled = schema
        .pointer_mut("/properties/reportsServer/properties/enabled")
        .and_then(Value::as_object_mut)
        .ok_or_eyre("missing reportsServer.enabled schema")?;
    if enabled.get("type") == Some(&json!("boolean")) {
        enabled.remove("type");
    }

    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("number", json!(1.5)),
        ("coercible string", json!("3")),
        ("other string", json!("not-a-value")),
        ("nonempty list", json!([{}])),
        ("nonempty map", json!({"unknown": true})),
    ];
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (label, enabled) in cases {
        let missing_tag = test_util::helm_values::coalesce_chart_values(
            &chart_dir,
            json!({"reportsServer": {"enabled": enabled}}),
        )?;
        let valid_tag = test_util::helm_values::coalesce_chart_values(
            &chart_dir,
            json!({"reportsServer": {"enabled": enabled}, "test": {"image": {"tag": "ok"}}}),
        )?;
        have.push((
            label,
            validator.is_valid(&missing_tag),
            validator.is_valid(&valid_tag),
        ));
        want.push((label, false, true));
    }
    sim_assert_eq!(have: have, want: want);
    let skip_readiness = test_util::helm_values::coalesce_chart_values(
        &chart_dir,
        json!({"reportsServer": {"enabled": "3", "waitForReady": false}}),
    )?;
    sim_assert_eq!(have: validator.is_valid(&skip_readiness), want: true);
    Ok(())
}

// Step 6a laws (ADR 0072 §6). Receipts: `transfer/receipts-6a/<law>` (Helm 4.2.3, `make.py`,
// `run.sh`, `verdicts.txt`); integer counts are also rendered through `--set` (ADR 0044).

fn include_repair_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            items: []
            after: "x"
        "#},
        &[
            "{{- range .Values.items }}{{- include \"repair\" $ }}{{- end }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  after: {{ upper .Values.after | quote }}
            "},
        ],
        "{{- define \"repair\" -}}{{- $_ := set .Values \"after\" \"ok\" -}}{{- end -}}\n",
    )
}

/// (6a-A) A helper included in the body writes the input; the write leaves the loop
/// (receipts `a_include_repair`: a1, a4 render).
#[test]
fn an_included_write_in_a_range_body_repairs_a_later_input() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_repair_schema()?,
        &[
            (
                "a1: a member runs the repair",
                json!({ "items": ["a"], "after": 7 }),
            ),
            (
                "a4: no member, string",
                json!({ "items": [], "after": "y" }),
            ),
        ],
        true,
    )
}

/// (6a-A) Without a member nothing repairs the input (receipt a2 aborts at `upper`).
#[test]
fn a_range_without_members_leaves_a_later_input_unrepaired() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_repair_schema()?,
        &[("a2: no member, integer", json!({ "items": [], "after": 7 }))],
        false,
    )
}

fn include_noop_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            items: []
            after: "x"
        "#},
        &[
            "{{- range .Values.items }}{{- include \"noop\" $ }}{{- end }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  after: {{ upper .Values.after | quote }}
            "},
        ],
        "{{- define \"noop\" -}}{{- end -}}\n",
    )
}

/// (6a1-M) A string renders whether or not members run (receipt `m_include_noop` m3).
#[test]
fn an_include_that_writes_nothing_accepts_a_later_string() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_noop_schema()?,
        &[(
            "m3: a member, string",
            json!({ "items": ["a"], "after": "y" }),
        )],
        true,
    )
}

/// (6a1-M) An included helper that writes nothing leaves the later abort in place: the body's
/// footprint is what it executed, not its text (receipts m1, m2 abort at `upper`).
#[test]
fn an_include_that_writes_nothing_keeps_a_later_abort() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_noop_schema()?,
        &[
            (
                "m1: a member, integer",
                json!({ "items": ["a"], "after": 7 }),
            ),
            ("m2: no member, integer", json!({ "items": [], "after": 7 })),
        ],
        false,
    )
}

fn include_flag_schema() -> eyre::Result<Value> {
    template_law_schema(
        "items: []\n",
        &[
            indoc! {r#"
                {{- $state := dict "first" true }}
                {{- range .Values.items }}
                {{- if not $state.first }}{{ $_ := upper . }}{{ end }}
                {{- include "mark" $state }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "{{- define \"mark\" -}}{{- $_ := set . \"first\" false -}}{{- end -}}\n",
    )
}

/// (6a-B) A flag an included helper clears skips only the first member
/// (receipts `b_include_flag`: b1, b2, b4 render).
#[test]
fn an_included_flag_skips_only_the_first_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_flag_schema()?,
        &[
            ("b1: integer, then string", json!({ "items": [7, "a"] })),
            ("b2: one integer", json!({ "items": [7] })),
            ("b4: strings", json!({ "items": ["a", "b"] })),
        ],
        true,
    )
}

/// (6a-B) The write carries into the next iteration, so later members are consumed
/// (receipt b3 aborts at `upper`).
#[test]
#[ignore = "target: ADR 0073 step 6b (ADR 0072 §6: carried state and positional members)"]
fn an_included_flag_rejects_a_later_integer_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &include_flag_schema()?,
        &[("b3: string, then integer", json!({ "items": ["a", 7] }))],
        false,
    )
}

/// (6a-C) A flag set by a member's value guards later consumers; no universal member
/// demand may follow from it (receipts `c_carried_flag`: c1, c2, c4 render; c3 aborts and
/// is not claimed).
#[test]
fn a_carried_flag_accepts_members_before_the_flag() -> eyre::Result<()> {
    let schema = template_law_schema(
        "items: []\n",
        &[
            indoc! {r#"
                {{- $found := false }}
                {{- range .Values.items }}
                {{- if $found }}{{ $_ := upper . }}{{ else if eq (toString .) "x" }}{{ $found = true }}{{ end }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("c1: integer, then x", json!({ "items": [7, "x"] })),
            ("c2: integers", json!({ "items": [7, 7] })),
            ("c4: x, then string", json!({ "items": ["x", "a"] })),
        ],
        true,
    )
}

fn member_field_schema() -> eyre::Result<Value> {
    template_law_schema(
        "count: []\n",
        &[
            "{{- range .Values.count }}{{ $_ := .name }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-D) Member structure read over a map member, no member, or a zero count, which
/// `--set count=0` renders (receipts `d_member_field`: d1, d5, d4.set render).
#[test]
fn a_member_field_read_accepts_map_members_and_a_zero_count() -> eyre::Result<()> {
    assert_helm_verdicts(
        &member_field_schema()?,
        &[
            ("d1: map member", json!({ "count": [{ "name": "a" }] })),
            ("d4: zero count", json!({ "count": 0 })),
            ("d5: no member", json!({ "count": [] })),
        ],
        true,
    )
}

/// (6a-D) A string member and a positive count abort in every transport: `.name` on a
/// string, and on the integer members `--set count=3` yields (receipts d2, d3, d3.set).
#[test]
fn a_member_field_read_rejects_scalar_members_and_positive_counts() -> eyre::Result<()> {
    assert_helm_verdicts(
        &member_field_schema()?,
        &[
            ("d2: string member", json!({ "count": ["a"] })),
            ("d3: count three", json!({ "count": 3 })),
        ],
        false,
    )
}

fn printing_count_schema() -> eyre::Result<Value> {
    template_law_schema(
        "count: []\n",
        &[
            "{{- range .Values.count }}{{ $_ := print . }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-E) A body that only prints iterates integer counts under `--set` (ADR 0044)
/// (receipts `e_printing_count`: e1.set, e2.set, e3 render).
#[test]
fn a_printing_range_body_accepts_integer_counts_and_lists() -> eyre::Result<()> {
    assert_helm_verdicts(
        &printing_count_schema()?,
        &[
            ("e1: count three", json!({ "count": 3 })),
            ("e2: count zero", json!({ "count": 0 })),
            ("e3: list", json!({ "count": ["a", 7] })),
        ],
        true,
    )
}

/// (6a-E) A string and a fractional number abort in every transport (receipts e4, e5).
#[test]
fn a_printing_range_body_rejects_strings_and_fractions() -> eyre::Result<()> {
    assert_helm_verdicts(
        &printing_count_schema()?,
        &[
            ("e4: string", json!({ "count": "abc" })),
            ("e5: fraction", json!({ "count": 2.5 })),
        ],
        false,
    )
}

fn member_tpl_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            items: []
            after: "x"
        "#},
        &[
            "{{- range .Values.items }}{{ $_ := tpl .template $ }}{{- end }}\n",
            CONFIG_MAP,
            indoc! {"
                data:
                  after: {{ upper .Values.after | quote }}
            "},
        ],
        "",
    )
}

/// (6a-F) A member program that writes repairs the later input
/// (receipts `f_member_tpl`: f2, f3, f4 render).
#[test]
fn a_member_program_in_a_range_body_accepts_a_repairing_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &member_tpl_schema()?,
        &[
            (
                "f2: repairing member",
                json!({ "items": [{ "template": "{{ $_ := set .Values \"after\" \"ok\" }}" }], "after": 7 }),
            ),
            (
                "f3: plain, then repairing member",
                json!({ "items": [{ "template": "plain" }, { "template": "{{ $_ := set .Values \"after\" \"ok\" }}" }], "after": 7 }),
            ),
            (
                "f4: plain member, string",
                json!({ "items": [{ "template": "plain" }], "after": "y" }),
            ),
        ],
        true,
    )
}

/// (6a-F) When every member program is action-free the later abort stands; the atom is
/// closed over the members at the loop exit (receipt f1 aborts at `upper`).
#[test]
fn a_plain_member_program_keeps_a_later_abort() -> eyre::Result<()> {
    assert_helm_verdicts(
        &member_tpl_schema()?,
        &[(
            "f1: plain member, integer",
            json!({ "items": [{ "template": "plain" }], "after": 7 }),
        )],
        false,
    )
}

// Step 6 laws from the Sol design review (agentmux 20261117T164516-0544b181), receipts in
// `transfer/receipts-6a/<law>`.

fn two_binder_count_schema() -> eyre::Result<Value> {
    template_law_schema(
        "count: []\n",
        &[
            "{{- range $k, $v := .Values.count }}{{ $_ := print $v }}{{- else }}{{ $_ := print \"empty\" }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-G) Two binders over a list run the body or `else` (receipt `g_two_binder_count` g3).
#[test]
fn two_binders_accept_an_empty_list() -> eyre::Result<()> {
    assert_helm_verdicts(
        &two_binder_count_schema()?,
        &[("g3: empty list", json!({ "count": [] }))],
        true,
    )
}

/// (6a-G, green on the line; 6a keeps it) Two binders over an integer abort before emptiness
/// is tested, so `else` never runs, in every transport (receipts g1, g2, g1.set, g2.set).
#[test]
fn two_binders_reject_every_integer_count() -> eyre::Result<()> {
    assert_helm_verdicts(
        &two_binder_count_schema()?,
        &[
            ("g1: count zero", json!({ "count": 0 })),
            ("g2: count two", json!({ "count": 2 })),
        ],
        false,
    )
}

fn shallow_snapshot_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            a: "x"
            b: "y"
        "#},
        &[
            indoc! {r#"
                {{- $m := dict "a" .Values.a "b" .Values.b }}
                {{- range $k, $v := $m }}
                {{- if eq $k "a" }}{{ $_ := set $m "b" "new" }}{{ end }}
                {{- $_ := upper $v }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-H) String entries render (receipt `h_shallow_snapshot` h2).
#[test]
fn a_range_snapshot_accepts_string_entries() -> eyre::Result<()> {
    assert_helm_verdicts(
        &shallow_snapshot_schema()?,
        &[("h2: strings", json!({ "a": "x", "b": "y" }))],
        true,
    )
}

/// (6a-H, green on the line; 6a keeps it) The entry value is captured when the range starts: a later `set` of the key does
/// not change the value the iteration sees (receipt h1 aborts at `upper`).
#[test]
fn a_range_snapshot_rejects_an_entry_overwritten_after_it_began() -> eyre::Result<()> {
    assert_helm_verdicts(
        &shallow_snapshot_schema()?,
        &[("h1: integer b", json!({ "a": "x", "b": 7 }))],
        false,
    )
}

/// (6a-H) Nested maps inside entries stay live: an earlier iteration's write reaches the later
/// member (receipt `h_nested_live` h3 renders).
#[test]
fn a_range_snapshot_keeps_nested_members_live() -> eyre::Result<()> {
    let schema = template_law_schema(
        "b: \"y\"\n",
        &[
            indoc! {r#"
                {{- $m := dict "a" (dict "v" "x") "b" (dict "v" .Values.b) }}
                {{- range $k, $v := $m }}
                {{- if eq $k "a" }}{{ $_ := set (get $m "b") "v" "ok" }}{{ end }}
                {{- $_ := upper $v.v }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("h3: integer b repaired", json!({ "b": 7 }))],
        true,
    )
}

/// (6a-I) A fact relative to the first member is not a fact about every member: no claim may
/// follow from relabelling the first iteration (receipts `i_first_relative` i1, i2 render; i3
/// aborts and is relational, so it is not claimed).
#[test]
fn a_first_member_comparison_accepts_equal_members() -> eyre::Result<()> {
    let schema = template_law_schema(
        "xs: []\n",
        &[
            "{{- range .Values.xs }}{{ if ne . (index $.Values.xs 0) }}{{ fail \"later\" }}{{ end }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("i1: equal members", json!({ "xs": ["a", "a"] })),
            ("i2: one member", json!({ "xs": ["a"] })),
        ],
        true,
    )
}

fn cross_member_repair_schema() -> eyre::Result<Value> {
    template_law_schema(
        "xs: []\n",
        &[
            "{{- range .Values.xs }}{{ $_ := tpl .p $ }}{{ $_ := upper .v }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-J) One member's program repairs a later member before its consumer runs
/// (receipt `j_cross_member_repair` j1 renders).
#[test]
fn an_earlier_member_program_accepts_a_later_repaired_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &cross_member_repair_schema()?,
        &[(
            "j1: the first program repairs the second value",
            json!({ "xs": [
                { "p": "{{ $_ := set (index .Values.xs 1) \"v\" \"ok\" }}", "v": "ok" },
                { "p": "", "v": 7 }
            ] }),
        )],
        true,
    )
}

/// (6a-J) When every member program is action-free, every member value is consumed
/// (receipt j2 aborts at `upper`).
#[test]
fn plain_member_programs_reject_an_integer_member() -> eyre::Result<()> {
    assert_helm_verdicts(
        &cross_member_repair_schema()?,
        &[(
            "j2: plain programs, integer second value",
            json!({ "xs": [{ "p": "", "v": "ok" }, { "p": "", "v": 7 }] }),
        )],
        false,
    )
}

fn guarded_member_schema() -> eyre::Result<Value> {
    template_law_schema(
        "xs: []\n",
        &[
            "{{- range .Values.xs }}{{ if .enabled }}{{ $_ := upper .name }}{{ end }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )
}

/// (6a-K) A guarded consumer demands nothing of the members its guard skips
/// (receipts `k_guarded_member` k1, k2 render).
#[test]
fn a_guarded_member_consumer_accepts_skipped_members() -> eyre::Result<()> {
    assert_helm_verdicts(
        &guarded_member_schema()?,
        &[
            (
                "k1: disabled, integer name",
                json!({ "xs": [{ "enabled": false, "name": 7 }] }),
            ),
            (
                "k2: enabled string, then disabled integer",
                json!({ "xs": [{ "enabled": true, "name": "a" }, { "enabled": false, "name": 7 }] }),
            ),
        ],
        true,
    )
}

/// (6a-K) The guarded consumer is a universal implication over every member
/// (receipts k3, k4 abort at `upper`).
#[test]
fn a_guarded_member_consumer_rejects_any_enabled_integer_name() -> eyre::Result<()> {
    assert_helm_verdicts(
        &guarded_member_schema()?,
        &[
            (
                "k3: enabled integer second",
                json!({ "xs": [{ "enabled": true, "name": "a" }, { "enabled": true, "name": 7 }] }),
            ),
            (
                "k4: enabled integer first",
                json!({ "xs": [{ "enabled": true, "name": 7 }] }),
            ),
        ],
        false,
    )
}

fn recursive_walk_schema() -> eyre::Result<Value> {
    template_law_schema(
        "root: {}\n",
        &["{{- $_ := include \"walk\" .Values.root }}\n", CONFIG_MAP],
        "{{- define \"walk\" -}}{{- if .next }}{{ include \"walk\" .next }}{{- else }}{{ upper .v }}{{- end }}{{- end -}}\n",
    )
}

/// (6e-L) A recursive walk renders when its leaf is a string (receipt `l_recursive_walk` l2).
#[test]
fn a_recursive_walk_accepts_a_string_leaf() -> eyre::Result<()> {
    assert_helm_verdicts(
        &recursive_walk_schema()?,
        &[(
            "l2: deep string leaf",
            json!({ "root": { "next": { "next": { "v": "a" } } } }),
        )],
        true,
    )
}

/// (6e-L) Without recursion the leaf is consumed directly (receipt l3 aborts).
#[test]
fn a_recursive_walk_rejects_an_integer_leaf_at_the_root() -> eyre::Result<()> {
    assert_helm_verdicts(
        &recursive_walk_schema()?,
        &[("l3: shallow integer leaf", json!({ "root": { "v": 7 } }))],
        false,
    )
}

/// (6e-L) The recursion descends its argument and aborts at the leaf (receipt l1).
#[test]
#[ignore = "target: ADR 0073 step 6e (a recursive call transfer over arguments and outcomes)"]
fn a_recursive_walk_rejects_a_deep_integer_leaf() -> eyre::Result<()> {
    assert_helm_verdicts(
        &recursive_walk_schema()?,
        &[(
            "l1: deep integer leaf",
            json!({ "root": { "next": { "next": { "v": 7 } } } }),
        )],
        false,
    )
}

// Step 6 laws from Sol's re-review of design v2 (agentmux 20261117T164516-0544b181, turn 2),
// receipts in `transfer/receipts-6a/<law>`.

/// (6a2-N) `--set count=3` yields int64 elements, so a body requiring int64 renders under the
/// transport union (ADR 0044; receipts `n_int64_elements` n1.set renders, n2).
#[test]
fn an_integer_count_accepts_a_body_requiring_int64_elements() -> eyre::Result<()> {
    let schema = template_law_schema(
        "count: []\n",
        &[
            "{{- range .Values.count }}{{ if not (kindIs \"int64\" .) }}{{ fail \"not int64\" }}{{ end }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("n1: count three", json!({ "count": 3 })),
            ("n2: empty list", json!({ "count": [] })),
        ],
        true,
    )
}

/// (6a2-N) The elements are never `int`, so a body requiring `int` aborts in every transport
/// (receipts `n_int_elements` n3, n3.set).
#[test]
#[ignore = "target: ADR 0073 step 6a2 (ADR 0072 §6: int64 integer-arm elements)"]
fn an_integer_count_rejects_a_body_requiring_int_elements() -> eyre::Result<()> {
    let schema = template_law_schema(
        "count: []\n",
        &[
            "{{- range .Values.count }}{{ if not (kindIs \"int\" .) }}{{ fail \"not int\" }}{{ end }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("n3: count three", json!({ "count": 3 }))],
        false,
    )
}

/// (6a1-O) A slice range reads each slot when it visits it: sorting the backing in an earlier
/// iteration changes what the later one appends (receipts `o_slice_slots_live`: o1 renders with
/// `$o = [b b]`).
#[test]
fn a_slice_range_reads_each_slot_when_visited() -> eyre::Result<()> {
    let schema = template_law_schema(
        "xs: []\n",
        &[
            indoc! {r#"
                {{- $s := toStrings .Values.xs }}{{- $o := list }}
                {{- range $s }}{{ $o = append $o . }}{{ $_ := sortAlpha $s }}{{- end }}
                {{- if has "a" $o }}{{ fail "a appended" }}{{ end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("o1: b, then a", json!({ "xs": ["b", "a"] }))],
        true,
    )
}

/// (6a1-P) A write under a computed key may hit any field, so it updates them weakly
/// (receipts `p_computed_key`: p1 renders).
#[test]
fn a_computed_key_write_in_a_loop_accepts_a_repaired_field() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            before: "x"
            key: "k"
            xs: []
        "#},
        &[
            indoc! {r#"
                {{- $d := dict "v" .Values.before }}
                {{- range .Values.xs }}{{ $_ := set $d $.Values.key "ok" }}{{- end }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  v: {{ upper $d.v | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "p1: the key hits v",
            json!({ "before": 7, "key": "v", "xs": ["a"] }),
        )],
        true,
    )
}

/// (6a2-Q) A member compared with the first member: only members equal to it are consumed
/// (receipts `q_mixed_members`: q1 renders; q2 aborts and is relational, so it is not claimed).
#[test]
fn a_first_member_equality_accepts_mixed_later_members() -> eyre::Result<()> {
    let schema = template_law_schema(
        "xs: []\n",
        &[
            "{{- range .Values.xs }}{{ if eq (toString .) (toString (index $.Values.xs 0)) }}{{ $_ := upper . }}{{ end }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("q1: string, then integer", json!({ "xs": ["a", 7] }))],
        true,
    )
}

fn bound_locality_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            first: "f"
            name: "n"
            xs: []
        "#},
        &[
            indoc! {r#"
                {{- $_ := upper .Values.first }}
                {{- $saved := .Values.name }}
                {{- $a := "" }}{{- $b := "" }}{{- $c := "" }}{{- $d := "" }}{{- $e := "" }}
                {{- range .Values.xs }}{{ $e = $d }}{{ $d = $c }}{{ $c = $b }}{{ $b = $a }}{{ $a = . }}{{- end }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  saved: {{ upper $saved | quote }}
                  e: {{ $e | quote }}
            "},
        ],
        "",
    )
}

/// (6a1-R) A loop whose carried bindings need more passes than the bound renders strings
/// (receipt `r_bound_locality` r3).
#[test]
fn a_loop_past_its_pass_bound_accepts_strings() -> eyre::Result<()> {
    assert_helm_verdicts(
        &bound_locality_schema()?,
        &[(
            "r3: strings",
            json!({ "first": "f", "name": "n", "xs": ["a", "b", "c", "d", "e", "f"] }),
        )],
        true,
    )
}

/// (6a1-R, Sol S7) The bound widens only what the loop carries: a scalar captured before it and a
/// fact recorded before it keep their demands (receipts r1, r2 abort at `upper`).
#[test]
fn a_loop_past_its_pass_bound_keeps_unrelated_facts() -> eyre::Result<()> {
    assert_helm_verdicts(
        &bound_locality_schema()?,
        &[
            (
                "r1: integer captured name",
                json!({ "first": "f", "name": 7, "xs": ["a", "b"] }),
            ),
            (
                "r2: integer first",
                json!({ "first": 7, "name": "n", "xs": ["a", "b"] }),
            ),
        ],
        false,
    )
}

// Step 6a1 laws from Sol's pre-landing review of 5863e6d9 (agentmux 20261117T215117-7f241ebd),
// receipts in `transfer/receipts-6a/<law>`.

/// Counts the `name` counter spans an analysis opens on this thread.
struct CounterLayer {
    name: &'static str,
    count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CounterLayer {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = attributes.metadata();
        if metadata.target() == "helm_schema_ir::counters" && metadata.name() == self.name {
            self.count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Runs `analysis` and counts the `name` counter spans it opens.
fn counted<T>(name: &'static str, analysis: impl FnOnce() -> T) -> (T, usize) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(CounterLayer {
        name,
        count: std::sync::Arc::clone(&count),
    });
    let result = tracing::subscriber::with_default(subscriber, analysis);
    (result, count.load(std::sync::atomic::Ordering::Relaxed))
}

/// (6a1-T) In-place sorts of shared slots reach a third-iteration state the second does not
/// cover: three members sort the backing to `abcd`, which skips the consumer (receipts
/// `t_slice_sort_third`: DCBA, CBAD, BACD, ABCD for zero to three members; t3 and t4 render, t0 to
/// t2 abort at `upper`).
#[test]
fn a_slice_sorted_in_place_reaches_its_third_iteration_state() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            xs: []
            label: "s"
        "#},
        &[
            indoc! {r#"
                {{- $s := splitList "," "d,c,b,a" }}
                {{- range .Values.xs }}{{ $_ := sortAlpha (slice $s 0 2) }}{{ $_ := sortAlpha (slice $s 1 3) }}{{ $_ := sortAlpha (slice $s 2 4) }}{{- end }}
                {{- if ne (join "" $s) "abcd" }}{{ $_ := upper .Values.label }}{{ end }}
            "#},
            CONFIG_MAP,
            indoc! {r#"
                data:
                  s: {{ join "" $s | upper | quote }}
            "#},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "t3: three members sort the backing",
            json!({ "xs": [1, 2, 3], "label": 7 }),
        )],
        true,
    )
}

fn escaping_dicts_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {r#"
            first: "f"
            name: "n"
            v: "s"
            xs: []
        "#},
        &[
            indoc! {r#"
                {{- $_ := upper .Values.first }}
                {{- $saved := .Values.name }}
                {{- $a := dict "v" "init" }}{{- $b := $a }}{{- $c := $a }}{{- $d := $a }}{{- $e := $a }}
                {{- range .Values.xs }}{{ $e = $d }}{{ $d = $c }}{{ $c = $b }}{{ $b = $a }}{{ $a = dict "v" $.Values.v }}{{- end }}
            "#},
            CONFIG_MAP,
            indoc! {"
                data:
                  saved: {{ upper $saved | quote }}
                  e: {{ $e.v | quote }}
            "},
        ],
        "",
    )
}

/// (6a1-U) Bindings that carry a fresh dictionary per member reach the pass bound, terminate,
/// and widen only themselves (receipts `u_escaping_dicts`: u1 and u4 render, u2 and u3 abort at
/// `upper`).
#[test]
fn escaping_dictionaries_past_the_pass_bound_terminate_locally() -> eyre::Result<()> {
    let (schema, bounds) = counted("loop_fixpoint_bound", escaping_dicts_schema);
    let schema = schema?;
    assert!(bounds > 0, "the chain must reach the pass bound");
    let document = |first: Value, name: Value, v: Value| json!({ "first": first, "name": name, "v": v, "xs": [1, 2, 3, 4, 5, 6] });
    assert_helm_verdicts(
        &schema,
        &[
            ("u1: strings", document(json!("f"), json!("n"), json!("s"))),
            ("u4: integer v", document(json!("f"), json!("n"), json!(7))),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "u2: integer name",
                document(json!("f"), json!(7), json!("s")),
            ),
            (
                "u3: integer first",
                document(json!(7), json!("n"), json!("s")),
            ),
        ],
        false,
    )
}

/// (6a1-W) A write to an input map first read inside the body changes the state the next
/// iteration starts from (receipts `w_materialized_input`: w1 renders, w2 and w3 abort at
/// `upper`).
#[test]
fn a_write_to_an_input_map_first_read_in_the_body_is_carried() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            cfg:
              flag: false
            label: "s"
            xs: []
        "#},
        &[
            indoc! {r#"
                {{- range .Values.xs }}
                {{- if $.Values.cfg.flag }}{{ $_ := set $.Values.cfg "ready" true }}{{ end }}
                {{- $_ := set $.Values.cfg "flag" true }}
                {{- end }}
                {{- if not .Values.cfg.ready }}{{ $_ := upper .Values.label }}{{ end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "w1: the second member sets ready",
            json!({ "cfg": { "flag": false }, "label": 7, "xs": [1, 2] }),
        )],
        true,
    )
}

/// The final schema of a chart whose files are given relative to its root, with the committed
/// Kubernetes schema bundle, so verdicts include the API server's demands on rendered fields.
pub(super) fn provider_law_schema(files: &[(&str, &str)]) -> eyre::Result<Value> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    for (path, source) in files {
        test_util::write(&chart_dir.join(path)?, source)?;
    }
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring: crate::generation::AuthoringPolicy {
            declared_types: crate::generation::DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: crate::provider::ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_owned()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            allow_net: false,
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            disable_k8s_schemas: false,
            crd_override_dir: Some(bundle.join("crds-catalog-cache")),
            ..Default::default()
        },
    });
    Ok(session.emit(crate::output::EmitRequest {
        reference_policy: crate::output::ReferencePolicy::SelfContained,
        output: crate::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: crate::output::DefinitionNames::Source,
        },
    })?)
}

/// The helper can repair a boolean in `ConfigMap` data only on the branch that runs it.
#[test]
fn skipped_writer_preserves_the_printed_map() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                change: false
                action: fix
                group: {data: {color: false}}
            "},
        ),
        (
            "templates/_helpers.tpl",
            r#"{{ define "fix" }}{{ $_ := set . "group" (dict "data" (dict "color" "ok")) }}{{ end }}"#,
        ),
        (
            "templates/z.yaml",
            "{{ if .Values.change }}{{ $_ := include .Values.action .Values }}{{ end }}",
        ),
        (
            "templates/m.yaml",
            &formatdoc! {"
                {CONFIG_MAP}data: {{{{ toYaml .Values.group.data | nindent 2 }}}}
            "},
        ),
    ])?;
    let values = |change: bool, color: Value| json!({"change": change, "action": "fix", "group": {"data": {"color": color}}});
    assert_helm_verdicts(
        &schema,
        &[
            ("repaired by the helper", values(true, json!(false))),
            ("already text", values(false, json!("ok"))),
        ],
        true,
    )?;
    assert_helm_verdicts(&schema, &[("skipped", values(false, json!(false)))], false)
}

#[test]
fn captured_sequence_member_keeps_its_render_guard_and_destination() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                enabled: true
                name: worker
            "},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "accountName" -}}fixed{{- end }}
                {{- define "pullSecrets" -}}
                imagePullSecrets:
                {{- if .Values.enabled }}
                  - name: {{ .Values.name }}
                {{- end }}
                {{- end }}
            "#},
        ),
        (
            "templates/account.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: ServiceAccount
                metadata:
                  name: {{ include "accountName" . }}
                {{ include "pullSecrets" . }}
            "#},
        ),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    for enabled in [false, true] {
        for name in [json!(true), json!("worker")] {
            let values = json!({ "enabled": enabled, "name": name });
            sim_assert_eq!(have: validator.is_valid(&values), want: !enabled || name.is_string(), "{values}");
        }
    }
    Ok(())
}

#[test]
fn guarded_placement_reads_its_prior_effects_at_their_shared_ancestor() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                run: false
                program: ''
                serviceAccount: {create: true, name: account}
            "},
        ),
        (
            "templates/account.yaml",
            indoc! {"
                {{- if .Values.run }}
                {{- $_ := tpl .Values.program $ }}
                {{- end }}
                {{- if .Values.serviceAccount.create }}
                apiVersion: v1
                kind: ServiceAccount
                metadata:
                  name: {{ .Values.serviceAccount.name }}
                {{- end }}
            "},
        ),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    for (run, program, name, accepted) in [
        (false, "", json!(true), false),
        (false, "", json!("account"), true),
        (
            true,
            r#"{{ $_ := set .Values.serviceAccount "name" "repaired" }}"#,
            json!(true),
            true,
        ),
    ] {
        let values = json!({"run": run, "program": program, "serviceAccount": {"create": true, "name": name}});
        sim_assert_eq!(have: validator.is_valid(&values), want: accepted);
    }
    Ok(())
}

const POD_WITH_ALTERNATIVE_CONTEXT: &str = indoc! {"
    apiVersion: v1
    kind: Pod
    metadata:
      name: review
    spec:
      containers: [{name: c, image: busybox}]
    {{- if .Values.a }}
      securityContext:
    {{- else }}
      dnsConfig:
    {{- end }}
"};

#[test]
fn yaml_arm_child_after_a_comment_and_guard() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD_WITH_ALTERNATIVE_CONTEXT}  # note
          {{{{- if .Values.b }}}}
            runAsUser: {{{{ .Values.uid }}}}
          {{{{- end }}}}
    "};
    let schema = provider_law_schema(&[("Chart.yaml", CHART), ("templates/pod.yaml", &template)])?;
    assert_helm_verdicts(
        &schema,
        &[
            ("integer UID", json!({"a": true, "b": true, "uid": 1000})),
            (
                "inactive child",
                json!({"a": true, "b": false, "uid": "ten"}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("string UID", json!({"a": true, "b": true, "uid": "ten"}))],
        false,
    )
}

#[test]
fn yaml_arm_child_after_a_column_zero_comment() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD_WITH_ALTERNATIVE_CONTEXT}# note
            runAsUser: {{{{ .Values.uid }}}}
    "};
    let schema = provider_law_schema(&[("Chart.yaml", CHART), ("templates/pod.yaml", &template)])?;
    assert_helm_verdicts(
        &schema,
        &[("integer UID", json!({"a": true, "uid": 1000}))],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("string UID", json!({"a": true, "uid": "ten"}))],
        false,
    )
}

#[test]
fn yaml_arm_child_from_indented_serialization() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD_WITH_ALTERNATIVE_CONTEXT}  {{{{- toYaml .Values.sub | nindent 4 }}}}
    "};
    let schema = provider_law_schema(&[("Chart.yaml", CHART), ("templates/pod.yaml", &template)])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "integer UID",
                json!({"a": true, "sub": {"runAsUser": 1000}}),
            ),
            (
                "DNS nameserver",
                json!({"a": false, "sub": {"nameservers": ["1.1.1.1"]}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "string UID",
                json!({"a": true, "sub": {"runAsUser": "ten"}}),
            ),
            (
                "unknown DNS field",
                json!({"a": false, "sub": {"runAsUser": 1000}}),
            ),
        ],
        false,
    )
}

#[test]
fn yaml_arm_child_on_a_deeper_scalar_line() -> eyre::Result<()> {
    let template = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: review
        spec:
          containers: [{name: c, image: busybox}]
        {{- if .Values.a }}
          serviceAccountName:
        {{- else }}
          restartPolicy:
        {{- end }}
            {{ .Values.val }}
    "};
    let plain = provider_law_schema(&[("Chart.yaml", CHART), ("templates/pod.yaml", template)])?;
    let quoted_template = template.replace("{{ .Values.val }}", r#""{{ .Values.val }}""#);
    let quoted = provider_law_schema(&[
        ("Chart.yaml", CHART),
        ("templates/pod.yaml", &quoted_template),
    ])?;
    let strings = [
        ("service account", json!({"a": true, "val": "my-sa"})),
        ("restart policy", json!({"a": false, "val": "Never"})),
        (
            "type-valid restart policy",
            json!({"a": false, "val": "my-sa"}),
        ),
    ];
    assert_helm_verdicts(&plain, &strings, true)?;
    assert_helm_verdicts(&quoted, &strings, true)?;
    let number = [("numeric service account", json!({"a": true, "val": 1000}))];
    assert_helm_verdicts(&quoted, &number, true)?;
    assert_helm_verdicts(&plain, &number, false)
}

/// (6a1-X, external-dns) A range whose body runs an unknown `tpl` needs the Rest passes, and
/// their exits must keep the document's placement facts: `serviceAccount.name` lands in a
/// `ServiceAccount`'s `metadata.name`, which the API server requires to be a string. Each selected
/// layout of the joined output completes on an allowance of its own, so the costly loop
/// alternatives no longer starve the others. The chart is corpus external-dns reduced to its
/// service account (receipt `x_edns_service_account/battery-probe`: Helm renders `name: true`,
/// Kubernetes rejects it; the line and main reject the document).
#[test]
fn a_loop_needing_rest_passes_keeps_its_placement_facts() -> eyre::Result<()> {
    let chart = test_util::workspace_testdata().join("charts/external-dns");
    let read = |path: &str| std::fs::read_to_string(chart.join(path));
    let (manifest, values, helpers, account) = (
        read("Chart.yaml")?,
        read("values.yaml")?,
        read("templates/_helpers.tpl")?,
        read("templates/serviceaccount.yaml")?,
    );
    let schema = provider_law_schema(&[
        ("Chart.yaml", &manifest),
        ("values.yaml", &values),
        ("templates/_helpers.tpl", &helpers),
        ("templates/serviceaccount.yaml", &account),
    ])?;
    // With annotations, the unknown `tpl` output may restructure the document, so neither the
    // line nor this transfer claims the field there.
    assert_helm_verdicts(
        &schema,
        &[(
            "x1: no annotations, boolean name",
            test_util::helm_values::coalesce_chart_values(
                &chart,
                json!({"serviceAccount": {"name": true}}),
            )?,
        )],
        false,
    )
}

/// The final schema of corpus chart `chart` with the committed Kubernetes schema bundle.
fn provider_corpus_schema(chart: &str) -> eyre::Result<Value> {
    let chart_dir = test_util::workspace_testdata().join("charts").join(chart);
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: VfsPath::new(vfs::PhysicalFS::new(chart_dir)).into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring: crate::generation::AuthoringPolicy {
            declared_types: crate::generation::DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: crate::provider::ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_owned()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            allow_net: false,
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            disable_k8s_schemas: false,
            crd_override_dir: Some(bundle.join("crds-catalog-cache")),
            ..Default::default()
        },
    });
    Ok(session.emit(crate::output::EmitRequest {
        reference_policy: crate::output::ReferencePolicy::SelfContained,
        output: crate::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: crate::output::DefinitionNames::Source,
        },
    })?)
}

/// (6a1-Y, longhorn) A render use is self-guarded when its condition proves its source truthy,
/// also when normalization factors that test through every arm of a disjunction: here the
/// `if and … (not (eq .Values.t "")) … else if eq .Values.t "k3s"` chain splits on `t`'s type.
/// Helm renders `namespaceOverride: false` (and `0`) through `.Release.Namespace`
/// (receipt `y_longhorn_namespace_falsy`); main accepts both, the transfer before this law
/// rejected both.
#[test]
fn a_disjunctive_self_guard_keeps_the_falsy_escape() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "release_namespace" -}}
        {{- if .Values.namespaceOverride -}}
        {{- .Values.namespaceOverride -}}
        {{- else -}}
        {{- .Release.Namespace -}}
        {{- end -}}
        {{- end -}}
    "#};
    let account = indoc! {r#"
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: a
          namespace: {{ include "release_namespace" . }}
    "#};
    let policy = indoc! {r#"
        {{- if and .Values.a .Values.c (not (eq .Values.t "")) }}
        kind: NetworkPolicy
        metadata:
          namespace: {{ include "release_namespace" . }}
        {{- else if eq .Values.t "k3s" }}
        {{- end }}
    "#};
    let schema = provider_law_schema(&[
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: longhorn
                version: 1.0.0
            "},
        ),
        (
            "values.yaml",
            indoc! {r#"
                namespaceOverride: ""
                a: false
                c: false
                t: ""
            "#},
        ),
        ("templates/_helpers.tpl", helpers),
        ("templates/sa.yaml", account),
        ("templates/np.yaml", policy),
    ])?;
    let document = |namespace: Value| json!({ "namespaceOverride": namespace, "a": false, "c": false, "t": "" });
    assert_helm_verdicts(
        &schema,
        &[
            ("y1: false", document(json!(false))),
            ("y2: zero", document(json!(0))),
        ],
        true,
    )
}

/// (6a1-Z, vpa) An arm guarded by its target's own truthiness never fires on a Helm-falsy input,
/// even when its member-host domain is incomplete, so it cannot keep the values.yaml base
/// (`type: object`) for those inputs. Helm renders `updater.podMonitor: false` (the whole
/// template is under `if .Values.updater.podMonitor`; receipt `z_vpa_pod_monitor_falsy`, the
/// a11 pair's probe); main and the line accept it, a11 rejected it. The values.yaml base now
/// holds under the incomplete arm's own guards, whose projection is inexact here, so a truthy
/// non-map is accepted as on the line.
#[test]
fn a_self_truthy_arm_leaves_falsy_inputs_open() -> eyre::Result<()> {
    let schema = provider_corpus_schema("vpa")?;
    assert_helm_verdicts(
        &schema,
        &[(
            "z1: updater.podMonitor false",
            r3b_values("vpa", json!({"updater": {"podMonitor": false}}))?,
        )],
        true,
    )
}

/// The reduced kube-prometheus-stack chart of the requirement laws: its values, helpers and the
/// alertmanager rule file, without dependencies.
fn kps_rule_files() -> eyre::Result<Vec<(&'static str, String)>> {
    let chart = test_util::workspace_testdata().join("charts/kube-prometheus-stack");
    let read = |path: &str| std::fs::read_to_string(chart.join(path));
    Ok(vec![
        (
            "Chart.yaml",
            "apiVersion: v2\nname: kube-prometheus-stack\nversion: 1.0.0\n".to_owned(),
        ),
        ("values.yaml", read("values.yaml")?),
        ("templates/_helpers.tpl", read("templates/_helpers.tpl")?),
        (
            "templates/prometheus/_rules.tpl",
            read("templates/prometheus/_rules.tpl")?,
        ),
        (
            "templates/prometheus/rules-1.14/alertmanager.rules.yaml",
            read("templates/prometheus/rules-1.14/alertmanager.rules.yaml")?,
        ),
    ])
}

/// (6a1-K, kube-prometheus-stack) The occurrences of one requirement group share almost all of
/// their guard graphs: every alert's `dig … .Values.customRules` runs below the same rule-file
/// prefix. One fold walks and imports each shared guard node once, and a group whose union
/// exhausts its allowance splits into parts that fold, so no occurrence's requirement widens
/// (before the shared walk, single occurrences fell back here).
#[test]
fn a_fold_charges_each_shared_guard_node_once() -> eyre::Result<()> {
    let files = kps_rule_files()?;
    let files = files
        .iter()
        .map(|(path, source)| (*path, source.as_str()))
        .collect::<Vec<_>>();
    let (schema, bounds) = counted("requirement_occurrence_bound", || {
        provider_law_schema(&files)
    });
    schema?;
    sim_assert_eq!(have: bounds, want: 0);
    Ok(())
}

/// (6a1-K) A requirement group is emitted in its smaller exact form, its union or the
/// conjunction of its parts, and a file's abort needs no earlier survival: the verdicts stay
/// Helm's. A string `customRules` aborts every enabled alert's `dig`; with the rule group off
/// nothing reads it and Helm renders (receipt `k_kps_rule_requirements`). The values.yaml
/// `type: object` base holds only under the incomplete member-host arms' own guards; the line
/// kept it beside them and rejected the second document (main accepts it).
#[test]
fn split_requirements_and_absorbing_failures_keep_helm_verdicts() -> eyre::Result<()> {
    let files = kps_rule_files()?;
    let files = files
        .iter()
        .map(|(path, source)| (*path, source.as_str()))
        .collect::<Vec<_>>();
    let schema = provider_law_schema(&files)?;
    let mut defaults = serde_yaml::from_str::<Value>(files[1].1)?;
    let validator = jsonschema::validator_for(&schema)?;
    let mut verdicts = Vec::new();
    verdicts.push(("defaults", validator.is_valid(&defaults)));
    defaults["customRules"] = json!("x");
    verdicts.push(("string customRules", validator.is_valid(&defaults)));
    defaults["defaultRules"]["rules"]["alertmanager"] = json!(false);
    verdicts.push((
        "group off, string customRules",
        validator.is_valid(&defaults),
    ));
    sim_assert_eq!(
        have: verdicts,
        want: vec![
            ("defaults", true),
            ("string customRules", false),
            ("group off, string customRules", true),
        ]
    );
    Ok(())
}

/// (6a1 exception, longhorn) A coalesced registry rendered as `{{ . }}/` into an image's plain
/// scalar: a list prints as `[map[]]/…`, which Helm's YAML parse rejects (receipt
/// `l_longhorn_image_registry_list`, Helm 4.2.3: the list aborts in YAML parsing, a string
/// renders).
#[test]
fn a_coalesced_list_rendered_into_a_plain_scalar_is_rejected() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r#"
                global:
                  imageRegistry: ""
                image:
                  registry: ""
                  repository: longhornio/manager
                  tag: v1
            "#},
        ),
        (
            "templates/d.yaml",
            indoc! {r"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                data:
                  image: {{ with (coalesce .Values.global.imageRegistry .Values.image.registry) }}{{ . }}/{{ end }}{{ .Values.image.repository }}:{{ .Values.image.tag }}
            "},
        ),
    ])?;
    let document = |registry: Value| {
        json!({
            "global": { "imageRegistry": registry },
            "image": { "registry": "", "repository": "longhornio/manager", "tag": "v1" },
        })
    };
    assert_helm_verdicts(
        &schema,
        &[("l1: a string registry", document(json!("reg.example")))],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("l2: a list registry", document(json!([{}])))],
        false,
    )
}

/// The default corpus schema with Kubernetes schemas off, so only template checks apply.
fn corpus_template_schema(chart: &str) -> eyre::Result<Value> {
    let chart_dir = test_util::workspace_testdata().join("charts").join(chart);
    let chart_dir = VfsPath::new(vfs::PhysicalFS::new(chart_dir));
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring: crate::generation::AuthoringPolicy::default(),
        provider: crate::provider::ProviderOptions {
            disable_k8s_schemas: true,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            ..Default::default()
        },
    });
    Ok(session.emit(crate::output::EmitRequest {
        reference_policy: crate::output::ReferencePolicy::SelfContained,
        output: crate::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: crate::output::DefinitionNames::Source,
        },
    })?)
}

fn r3b_values(chart: &str, overrides: Value) -> eyre::Result<Value> {
    let path = test_util::workspace_testdata().join("charts").join(chart);
    Ok(test_util::helm_values::coalesce_chart_values(
        &path, overrides,
    )?)
}

/// datadog `commonLabels` is serialized with `toYaml` into a labels mapping's entries. A
/// non-empty scalar or list there is not a mapping entry, so Helm 4.2.3 rejects
/// `commonLabels: 1.5` (`agent-services.yaml`: could not find expected ':'). Receipts
/// `transfer/receipts-6a/s_datadog_common_labels` (5 hashes in `hashes.txt`).
#[test]
fn datadog_common_labels_reject_a_number_in_mapping_entries() -> eyre::Result<()> {
    assert_helm_verdicts(
        &corpus_template_schema("datadog")?,
        &[(
            "c1: number",
            r3b_values("datadog", json!({"commonLabels": 1.5}))?,
        )],
        false,
    )
}

/// (6a1 exception control) A labels map renders (receipt c2).
#[test]
fn datadog_common_labels_accept_a_labels_map() -> eyre::Result<()> {
    assert_helm_verdicts(
        &corpus_template_schema("datadog")?,
        &[(
            "c2: map",
            r3b_values("datadog", json!({"commonLabels": {"team": "dev"}}))?,
        )],
        true,
    )
}

/// The datadog shape without the chart: a helper's entries and a guarded `toYaml` of the labels,
/// captured and indented into `metadata.labels`. Only a mapping keeps the peers' mapping; any other
/// truthy value is a bare node among its entries, which Helm's YAML parse rejects (receipt
/// `transfer/receipts-lanec3/labels-splice`). `entries` are the helper's lines before the splice.
fn spliced_labels_schema(values: &str, entries: &str) -> eyre::Result<Value> {
    let helpers = formatdoc! {r#"
        {{{{- define "law.labels" -}}}}
        {entries}
        {{{{- if .Values.commonLabels }}}}
        {{{{ toYaml .Values.commonLabels }}}}
        {{{{- end }}}}
        {{{{- end -}}}}
    "#};
    law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", values),
        ("templates/_helpers.tpl", &helpers),
        (
            "templates/cm.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                  labels:
                {{ include "law.labels" . | indent 4 }}
            "#},
        ),
    ])
}

/// The splice verdicts of `commonLabels` once every entry before it is known to stay in its
/// mapping: Helm rejects each truthy non-mapping and renders mappings and falsy values.
fn assert_labels_splice_verdicts(schema: &Value, document: &Value) -> eyre::Result<()> {
    let with = |labels: Value| labels_document(document, labels);
    assert_helm_verdicts(
        schema,
        &[
            ("number", with(json!(1.5))?),
            ("string", with(json!("3"))?),
            ("boolean", with(json!(true))?),
            ("list", with(json!([{}]))?),
        ],
        false,
    )?;
    assert_labels_splice_acceptances(schema, document)
}

/// The acceptance half of [`assert_labels_splice_verdicts`]: mappings and falsy values render.
fn assert_labels_splice_acceptances(schema: &Value, document: &Value) -> eyre::Result<()> {
    let with = |labels: Value| labels_document(document, labels);
    assert_helm_verdicts(
        schema,
        &[
            ("labels", with(json!({"team": "dev"}))?),
            ("empty", with(json!({}))?),
            ("false", with(json!(false))?),
        ],
        true,
    )
}

fn labels_document(document: &Value, labels: Value) -> eyre::Result<Value> {
    let mut document = document.clone();
    document
        .as_object_mut()
        .ok_or_eyre("a values document is a mapping")?
        .insert("commonLabels".to_owned(), labels);
    Ok(document)
}

#[test]
fn spliced_labels_reject_every_truthy_non_mapping() -> eyre::Result<()> {
    let schema = spliced_labels_schema("commonLabels: {}\n", "helm.sh/chart: law")?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

/// A peer entry printing a string drawn from a finite-state language (`typeOf` of a number is
/// `float64` or `int64`) stays a plain scalar on every spelling, raw or after edits that keep every
/// spelling (`trunc 7`, `trimSuffix "-"`) and a case mapping, so the image verdicts follow
/// (receipt `transfer/receipts-lanec3/domain-image`, Helm 4.2.3).
#[test]
fn a_string_domain_peer_keeps_the_image_verdicts() -> eyre::Result<()> {
    let schema = image_schema(
        "",
        &[
            "  kind: {{ typeOf .Values.count }}\n",
            r#"  short: {{ typeOf .Values.count | trunc 7 | trimSuffix "-" | upper }}"#,
            "\n",
        ]
        .concat(),
        "",
    )?;
    let document = |registry: Value| image_document(registry, &json!({"count": 1}));
    assert_helm_verdicts(&schema, &[("list", document(json!([{}]))?)], false)?;
    assert_helm_verdicts(
        &schema,
        &[("string", document(json!("reg.example"))?)],
        true,
    )
}

/// A `ConfigMap` after `prefix`, whose `data` holds `before`, an image whose registry is a coalesced
/// value printed into a plain scalar, and `after` (`before` and `after` are whole lines indented
/// for `data`). A list registry prints as `[map[]]/`, which Helm's YAML parse rejects.
fn image_schema(prefix: &str, before: &str, after: &str) -> eyre::Result<Value> {
    let image = r"  image: {{ with (coalesce .Values.global.imageRegistry .Values.image.registry) }}{{ . }}/{{ end }}{{ .Values.image.repository }}:{{ .Values.image.tag }}";
    let template = [
        prefix,
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
        "},
        before,
        image,
        "\n",
        after,
    ]
    .concat();
    law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r#"
                count: 1
                x: ""
                global:
                  imageRegistry: ""
                image:
                  registry: ""
                  repository: longhornio/manager
                  tag: v1
            "#},
        ),
        ("templates/d.yaml", &template),
    ])
}

fn image_document(registry: Value, extra: &Value) -> eyre::Result<Value> {
    let mut document = json!({
        "count": 1,
        "x": "",
        "global": {"imageRegistry": null},
        "image": {"registry": "", "repository": "longhornio/manager", "tag": "v1"},
    });
    document["global"]["imageRegistry"] = registry;
    let fields = document
        .as_object_mut()
        .ok_or_eyre("a values document is a mapping")?;
    for (key, value) in extra.as_object().ok_or_eyre("extra fields are a mapping")? {
        fields.insert(key.clone(), value.clone());
    }
    Ok(document)
}

/// Fresh nondeterministic branch choices around unknown programs reach a fixpoint: every pass
/// states the same atom, which the validity chain holds once, so the loop needs no validity Top
/// (ADR 0072 §2, §10).
#[test]
fn fresh_loop_validity_assumptions_terminate_with_a_counter() -> eyre::Result<()> {
    let (schema, bounds) = counted("loop_assumption_top", || {
        template_law_schema(
            indoc! {"
                program: plain
                name: ok
            "},
            &[
                indoc! {r#"
                {{- $_ := upper .Values.name }}
                {{- range 64 }}
                  {{- if eq (randAlpha 1) "a" }}{{ $_ := tpl $.Values.program $ }}{{ end }}
                {{- end }}
            "#},
                CONFIG_MAP,
            ],
            "",
        )
    });
    let schema = schema?;
    sim_assert_eq!(have: bounds, want: 0);
    assert_helm_verdicts(
        &schema,
        &[("plain program", json!({"program": "plain", "name": "ok"}))],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "earlier consumption",
            json!({"program": "plain", "name": 7}),
        )],
        false,
    )
}

/// (6a1 rework item 1, ADR 0072 §2, §10) Facts after the loop, in the template and in a helper's
/// caller, keep the one validity atom every pass states, beside their guard. Helm aborts at
/// `upper` on `after: 7` for every choice `randAlpha` makes.
#[test]
fn a_loop_assumption_top_keeps_the_facts_after_the_loop() -> eyre::Result<()> {
    const LOOP: &str = indoc! {r#"
        {{- range 64 }}
          {{- if eq (randAlpha 1) "a" }}{{ $_ := tpl $.Values.program $ }}{{ end }}
        {{- end }}
    "#};
    let direct = format!("{LOOP}{{{{- $_ := upper .Values.after }}}}\n");
    let helper = format!("{{{{- define \"law.loop\" }}}}{LOOP}{{{{- end }}}}\n");
    for (template, helpers) in [
        (direct, String::new()),
        (
            "{{- include \"law.loop\" . }}{{- $_ := upper .Values.after }}\n".to_owned(),
            helper,
        ),
    ] {
        let (schema, bounds) = counted("loop_assumption_top", || {
            template_law_schema(
                indoc! {"
                    program: plain
                    after: ok
                "},
                &[template.as_str(), CONFIG_MAP],
                &helpers,
            )
        });
        let schema = schema?;
        sim_assert_eq!(have: bounds, want: 0, "{template}");
        assert_helm_verdicts(
            &schema,
            &[("plain program", json!({"program": "plain", "after": "ok"}))],
            true,
        )?;
        assert_helm_verdicts(
            &schema,
            &[(
                "consumption after the loop",
                json!({"program": "plain", "after": 7}),
            )],
            false,
        )?;
    }
    Ok(())
}

/// The exact second iteration consumes bad before the carried binding loses its identity.
#[test]
fn rest_keeps_consumptions_proved_before_widening() -> eyre::Result<()> {
    let schema = template_law_schema(
        "bad: ok\n",
        &[
            indoc! {r#"
                {{- $x := "ok" }}{{ $next := .Values.bad }}
                {{- range 64 }}
                  {{- $_ := upper $x }}{{ $x = $next }}{{ $next = "ok" }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("second iteration aborts", json!({"bad": 7}))],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("all iterations render", json!({"bad": "ok"}))],
        true,
    )
}

/// An open-source merge changes a late input map even when neither map has explicit fields.
#[test]
fn a_late_layered_remainder_reaches_the_next_iteration() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {"
            cfg: {}
            source: {}
            label: ok
        "},
        &[
            indoc! {r#"
                {{- range 64 }}
                  {{- if hasKey $.Values.cfg "carry" }}{{ $_ := upper $.Values.label }}{{ end }}
                  {{- $_ := mergeOverwrite $.Values.cfg $.Values.source }}
                {{- end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "the second iteration consumes label",
            json!({"cfg": {}, "source": {"carry": true}, "label": 7}),
        )],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "an empty source never adds carry",
            json!({"cfg": {}, "source": {}, "label": 7}),
        )],
        true,
    )
}

/// Lane C step 3 law set (Astra item 3): the release name before a labels splice. Helm validates
/// the name (1 to 53 bytes of its DNS grammar) before rendering, so a quoted name closes its
/// scalar, `trunc 63 | trimSuffix "-"` leaves it unchanged, and the splice verdicts follow
/// (receipts `transfer/receipts-lanec3/release-{quoted,raw}`, Helm 4.2.3).
#[test]
fn a_quoted_release_name_peer_keeps_the_splice_verdicts() -> eyre::Result<()> {
    let schema = spliced_labels_schema(
        "commonLabels: {}\n",
        indoc! {r"
            helm.sh/chart: law
            instance: {{ .Release.Name | quote }}"},
    )?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

#[test]
fn a_truncated_release_name_peer_keeps_the_splice_verdicts() -> eyre::Result<()> {
    let schema = spliced_labels_schema(
        "commonLabels: {}\n",
        indoc! {r#"
            helm.sh/chart: law
            name: {{ .Release.Name | trunc 63 | trimSuffix "-" }}"#},
    )?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

/// The datadog fullname arm: the name joined with the chart name, truncated and trimmed as a
/// whole, inside double quotes (receipt `transfer/receipts-lanec3/release-printf`).
#[test]
fn a_composed_release_name_peer_keeps_the_splice_verdicts() -> eyre::Result<()> {
    let schema = spliced_labels_schema(
        "commonLabels: {}\n",
        indoc! {r#"
            helm.sh/chart: law
            name: "{{ printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" }}""#},
    )?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

/// A parent chart `graph` with one dependency `child`: each body precedes a `ConfigMap`. Helm runs
/// the child's file first (deeper paths first), and both see one shared Release map.
fn release_graph_schema(
    parent_body: &str,
    child_body: &str,
    child_values: &str,
) -> eyre::Result<Value> {
    let parent = formatdoc! {"
        {parent_body}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: graph
    "};
    let child = formatdoc! {"
        {child_body}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: child
    "};
    law_schema(&[
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: graph
                version: 0.1.0
                dependencies:
                  - name: child
                    version: 0.1.0
            "},
        ),
        ("values.yaml", "{}\n"),
        ("templates/root.yaml", &parent),
        (
            "charts/child/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: child
                version: 0.1.0
            "},
        ),
        ("charts/child/values.yaml", child_values),
        ("charts/child/templates/child.yaml", &child),
    ])
}

fn child_raw(raw: Value) -> Value {
    let mut document = json!({"child": {"raw": null, "global": {}}});
    document["child"]["raw"] = raw;
    document
}

/// A child's write to `.Release`, directly or through an alias, reaches the parent's later read:
/// `upper` of the written number aborts (receipts
/// `transfer/receipts-lanec3/release-write-{direct,shallow,pick}`).
#[test]
fn a_child_write_to_release_reaches_the_parent_read() -> eyre::Result<()> {
    for child in [
        r#"{{ $_ := set .Release "Service" .Values.raw }}"#,
        r#"{{ $r := .Release }}{{ $_ := set $r "Service" .Values.raw }}"#,
        r#"{{ $r := (pick $ "Release").Release }}{{ $_ := set $r "Service" .Values.raw }}"#,
    ] {
        let schema =
            release_graph_schema("{{ $_ := upper .Release.Service }}", child, "raw: ok\n")?;
        assert_helm_verdicts(&schema, &[("integer", child_raw(json!(7)))], false)?;
        assert_helm_verdicts(&schema, &[("string", child_raw(json!("text")))], true)?;
    }
    Ok(())
}

/// A write to a deep copy, or a rebinding of the child's own root slot, leaves the shared map
/// alone (receipts `transfer/receipts-lanec3/release-write-{deep,rebind}`).
#[test]
fn a_child_write_to_a_release_copy_stays_in_the_child() -> eyre::Result<()> {
    for child in [
        r#"{{ $r := deepCopy .Release }}{{ $_ := set $r "Service" .Values.raw }}"#,
        r#"{{ $_ := set $ "Release" (dict "Service" .Values.raw) }}"#,
    ] {
        let schema =
            release_graph_schema("{{ $_ := upper .Release.Service }}", child, "raw: ok\n")?;
        assert_helm_verdicts(
            &schema,
            &[
                ("integer", child_raw(json!(7))),
                ("string", child_raw(json!("text"))),
            ],
            true,
        )?;
    }
    Ok(())
}

fn release_tpl_schema() -> eyre::Result<Value> {
    release_graph_schema(
        r#"{{ if kindIs "string" .Release.Name }}{{ fail "name is still text" }}{{ end }}"#,
        "{{ tpl .Values.program $ }}",
        "program: \"\"\n",
    )
}

fn child_program(program: &str) -> Value {
    json!({"child": {"program": program, "global": {}}})
}

/// An earlier child runs a values-supplied `tpl` program against `$`: a program that renames the
/// release reaches the parent's read, so the name is unknown there (receipt
/// `transfer/receipts-lanec3/release-tpl-opaque`, `renames` exit 0).
#[test]
fn an_opaque_child_program_leaves_the_release_name_unknown() -> eyre::Result<()> {
    assert_helm_verdicts(
        &release_tpl_schema()?,
        &[(
            "renames",
            child_program(r#"{{ $_ := set .Release "Name" 7 }}"#),
        )],
        true,
    )
}

/// An action-free program writes nothing, so the parent still sees the validated name and fails
/// (same receipt, `action-free` exit 1).
#[test]
fn an_action_free_child_program_keeps_the_release_name() -> eyre::Result<()> {
    assert_helm_verdicts(
        &release_tpl_schema()?,
        &[("action-free", child_program(""))],
        false,
    )
}

/// The longhorn shape: a raw `.Release.Namespace` line before an image whose registry is a
/// coalesced value printed into a plain scalar. The initial namespace is an installable RFC 1123
/// label (ADR 0072), so it keeps the mapping and the image verdicts follow. `prefix` precedes
/// the `ConfigMap` (receipts `transfer/receipts-lanec3/namespace-{raw,override,write}`, Helm 4.2.3
/// under 1- and 63-byte namespaces).
fn namespace_image_schema(prefix: &str, namespace: &str) -> eyre::Result<Value> {
    let template = formatdoc! {r"
        {prefix}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
          namespace: {namespace}
        data:
          image: {{{{ with (coalesce .Values.global.imageRegistry .Values.image.registry) }}}}{{{{ . }}}}/{{{{ end }}}}{{{{ .Values.image.repository }}}}:{{{{ .Values.image.tag }}}}
    "};
    law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r#"
                global:
                  imageRegistry: ""
                namespaceOverride: ""
                ns: ""
                image:
                  registry: ""
                  repository: longhornio/manager
                  tag: v1
            "#},
        ),
        ("templates/d.yaml", &template),
    ])
}

fn namespace_document(registry: Value, extra: &Value) -> eyre::Result<Value> {
    let mut document = json!({
        "global": {"imageRegistry": null},
        "namespaceOverride": "",
        "ns": "",
        "image": {"registry": "", "repository": "longhornio/manager", "tag": "v1"},
    });
    document["global"]["imageRegistry"] = registry;
    let fields = document
        .as_object_mut()
        .ok_or_eyre("a values document is a mapping")?;
    for (key, value) in extra.as_object().ok_or_eyre("extra fields are a mapping")? {
        fields.insert(key.clone(), value.clone());
    }
    Ok(document)
}

#[test]
fn a_raw_release_namespace_keeps_the_image_verdicts() -> eyre::Result<()> {
    let schema = namespace_image_schema("", "{{ .Release.Namespace }}")?;
    let none = json!({});
    assert_helm_verdicts(
        &schema,
        &[("string", namespace_document(json!("reg.example"), &none)?)],
        true,
    )
}

/// The installable namespace never opens a flow token, so a list registry after it still fails.
#[test]
fn an_initial_release_namespace_keeps_the_image_rejections() -> eyre::Result<()> {
    let none = json!({});
    for namespace in [
        "{{ .Release.Namespace }}",
        "{{ default .Release.Namespace .Values.namespaceOverride }}",
    ] {
        let schema = namespace_image_schema("", namespace)?;
        assert_helm_verdicts(
            &schema,
            &[("list", namespace_document(json!([{}]), &none)?)],
            false,
        )?;
    }
    Ok(())
}

/// A truthy override prints values text instead, which keeps its own input semantics.
#[test]
fn a_namespace_override_keeps_the_image_verdicts() -> eyre::Result<()> {
    let schema = namespace_image_schema(
        "",
        "{{ default .Release.Namespace .Values.namespaceOverride }}",
    )?;
    let none = json!({});
    let team = json!({"namespaceOverride": "team-a"});
    // A truthy override may change the YAML layout (receipt `namespace-override-layout`).
    let layout = json!({"namespaceOverride": "x\n  extra: y"});
    assert_helm_verdicts(
        &schema,
        &[("list override", namespace_document(json!([{}]), &team)?)],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("string", namespace_document(json!("reg.example"), &none)?),
            (
                "string override",
                namespace_document(json!("reg.example"), &team)?,
            ),
            (
                "string layout",
                namespace_document(json!("reg.example"), &layout)?,
            ),
        ],
        true,
    )
}

/// A write before the read replaces the initial namespace with values text.
#[test]
fn a_written_release_namespace_keeps_the_image_verdicts() -> eyre::Result<()> {
    let schema = namespace_image_schema(
        r#"{{- $_ := set .Release "Namespace" .Values.ns }}"#,
        "{{ .Release.Namespace }}",
    )?;
    let team = json!({"ns": "team-a"});
    let colon = json!({"ns": "a: b"});
    assert_helm_verdicts(
        &schema,
        &[
            ("list", namespace_document(json!([{}]), &team)?),
            (
                "string colon",
                namespace_document(json!("reg.example"), &colon)?,
            ),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("string", namespace_document(json!("reg.example"), &team)?)],
        true,
    )
}

/// A chart writes a member of the one Release map; the name it set before is still read after it
/// (receipt `transfer/receipts-lanec3/release-own-write-literal-seeded`).
#[test]
fn a_chart_write_to_another_release_member_keeps_the_name() -> eyre::Result<()> {
    let schema = spliced_labels_schema(
        "commonLabels: {}\n",
        indoc! {r#"
            {{- $_ := set .Release "Name" "law" }}
            {{- $_ := set .Release "temp_vars" dict }}
            {{- if not (index .Release "temp_vars") }}{{ $_ := set .Release "temp_vars" dict }}{{ end }}
            {{- if not (index .Release.temp_vars "password") }}{{ $_ := set .Release.temp_vars "password" "generated" }}{{ end }}
            secret: {{ index .Release.temp_vars "password" }}
            instance: {{ .Release.Name | quote }}"#},
    )?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

/// jira's exact shape keys the member by a text built from the name (receipt
/// `transfer/receipts-lanec3/release-own-write`).
#[test]
#[ignore = "a read through a computed map key after a write through the same key is unknown (map key identity, not Release)"]
fn a_chart_write_through_a_computed_release_key_keeps_the_name() -> eyre::Result<()> {
    let schema = spliced_labels_schema(
        "commonLabels: {}\n",
        indoc! {r#"
            {{- if not (index .Release "temp_vars") }}{{ $_ := set .Release "temp_vars" dict }}{{ end }}
            {{- $key := printf "%s_%s" .Release.Name "password" }}
            {{- if not (index .Release.temp_vars $key) }}{{ $_ := set .Release.temp_vars $key "generated" }}{{ end }}
            secret: {{ index .Release.temp_vars $key }}
            instance: {{ .Release.Name | quote }}"#},
    )?;
    assert_labels_splice_verdicts(&schema, &json!({}))
}

/// A chart's own write to the name reaches its later read (receipt
/// `transfer/receipts-lanec3/release-name-write`).
#[test]
fn a_chart_write_to_the_release_name_reaches_its_read() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "name: x\n"),
        (
            "templates/cm.yaml",
            &[
                r#"{{- $_ := set .Release "Name" .Values.name }}{{ $_ := upper .Release.Name }}"#,
                "\n",
                CONFIG_MAP,
            ]
            .concat(),
        ),
    ])?;
    assert_helm_verdicts(&schema, &[("integer", json!({"name": 7}))], false)?;
    assert_helm_verdicts(&schema, &[("string", json!({"name": "text"}))], true)
}

/// The datadog fullname helper: `printf "%s-%s"` of the name and the chart name (or an override),
/// truncated and trimmed as a whole, in double quotes and plain. Without an override the text is at
/// most 53 + 1 + 3 bytes and ends in the chart name's last letter, so both edits are identities
/// (receipt `transfer/receipts-lanec3/release-fullname`).
fn release_fullname_schema() -> eyre::Result<Value> {
    law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
            commonLabels: {}
            nameOverride: \"\"
        "},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "law.fullname" -}}
                {{- $name := default .Chart.Name .Values.nameOverride -}}
                {{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
                {{- end -}}
                {{- define "law.labels" -}}
                helm.sh/chart: law
                app: "{{ include "law.fullname" . }}"
                name: {{ include "law.fullname" . }}
                {{- if .Values.commonLabels }}
                {{ toYaml .Values.commonLabels }}
                {{- end }}
                {{- end -}}
            "#},
        ),
        (
            "templates/cm.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                  labels:
                {{ include "law.labels" . | indent 4 }}
            "#},
        ),
    ])
}

#[test]
fn a_composed_fullname_without_override_keeps_the_splice_verdicts() -> eyre::Result<()> {
    assert_labels_splice_verdicts(&release_fullname_schema()?, &json!({"nameOverride": ""}))
}

/// An override is values text of any length: the edits are not identities there, and a labels
/// map still renders.
#[test]
fn a_composed_fullname_with_override_accepts_a_labels_map() -> eyre::Result<()> {
    assert_helm_verdicts(
        &release_fullname_schema()?,
        &[(
            "labels override",
            json!({"nameOverride": "custom", "commonLabels": {"team": "dev"}}),
        )],
        true,
    )
}

/// `trimSuffix` applies to the whole printed text, never to one part: `a-` followed by `b` is
/// `a-b`, so the comparison with `ab` never fails (receipt `transfer/receipts-lanec3/cross-part-trim`).
#[test]
fn a_whole_text_trim_does_not_apply_to_one_part() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "b: \"\"\n"),
        (
            "templates/cm.yaml",
            &[
                r#"{{- if eq (printf "a-%s" .Values.b | trimSuffix "-") "ab" }}{{ fail "joined across parts" }}{{ end }}"#,
                "\n",
                CONFIG_MAP,
            ]
            .concat(),
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            ("b", json!({"b": "b"})),
            ("empty", json!({"b": ""})),
            ("dash", json!({"b": "-"})),
            ("b dash", json!({"b": "b-"})),
        ],
        true,
    )
}

/// An earlier `tpl` of values text in the same chart may rename the release the chart named first;
/// the image line that renders only for a text name is rejected exactly when the program is
/// action-free (receipt `transfer/receipts-lanec3/tpl-same-chart-image-seeded`).
#[test]
fn a_same_chart_program_keeps_the_image_only_when_action_free() -> eyre::Result<()> {
    let schema = image_schema(
        indoc! {"
            {{- $_ := set .Release \"Name\" \"law\" }}
            {{- $_ := tpl (toYaml .Values.x) $ }}
        "},
        "  {{- if kindIs \"string\" .Release.Name }}\n",
        "  {{- end }}\n",
    )?;
    let renames = r#"{{ $_ := set .Release "Name" 7 }}"#;
    let document = |registry: Value, x: Value| image_document(registry, &json!({"x": x}));
    assert_helm_verdicts(
        &schema,
        &[
            ("action-free", document(json!([{}]), json!("plain"))?),
            (
                "action-free map",
                document(json!([{}]), json!({"a": ["plain"], "b": {}}))?,
            ),
            (
                "brace space",
                document(json!([{}]), json!("{ {not an action}"))?,
            ),
        ],
        false,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("renames", document(json!([{}]), json!(renames))?),
            (
                "renames nested",
                document(json!([{}]), json!({"a": [renames]}))?,
            ),
            ("string", document(json!("reg.example"), json!("plain"))?),
        ],
        true,
    )
}

/// A choice whose only text arm lies beyond the layout's search bound still lays out as a choice
/// (or widens), never as one scalar token: `kz: v` is a mapping entry (receipt
/// `transfer/receipts-lanec3/deep-text-choice`, 70 nested arms).
#[test]
fn a_deep_text_arm_is_not_read_as_a_scalar() -> eyre::Result<()> {
    let arms = 70;
    let mut values = String::from("k: \"\"\n");
    let mut template = String::from(indoc! {r#"
        {{- define "law.text" -}}
        kz: v
        {{- end -}}
        {{- $v := include "law.text" . }}
    "#});
    for arm in 1..=arms {
        let keyword = if arm == 1 { "if" } else { "else if" };
        writeln!(values, "s{arm}: \"\"")?;
        writeln!(
            template,
            r#"{{{{- {keyword} eq .Values.k "{arm}" }}}}{{{{ $v = .Values.s{arm} }}}}"#
        )?;
    }
    template.push_str(indoc! {"
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          {{ $v }}
    "});
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", &values),
        ("templates/cm.yaml", &template),
    ])?;
    assert_helm_verdicts(&schema, &[("text arm", json!({"k": "none"}))], true)
}

fn release_alias_schema() -> eyre::Result<Value> {
    release_graph_schema(
        r#"{{ $_ := set .Values.child.r "Service" "changed" }}{{ if eq .Release.Service "Helm" }}{{ fail "release not shared" }}{{ end }}"#,
        r#"{{ if .Values.export }}{{ $_ := set .Values "r" .Release }}{{ end }}"#,
        indoc! {"
            r: {}
            export: true
        "},
    )
}

fn child_export(export: bool) -> Value {
    json!({"child": {"r": {}, "export": export, "global": {}}})
}

/// An earlier child exports an alias of the one Release map into its values without writing
/// the map; the parent writes through the alias and reads the change (Astra's counterexample to a
/// per-instance hand-off; receipt `transfer/receipts-lanec3/release-alias-export`, exit 0).
#[test]
fn a_release_alias_exported_by_a_child_reaches_the_parent() -> eyre::Result<()> {
    assert_helm_verdicts(
        &release_alias_schema()?,
        &[("export", child_export(true))],
        true,
    )
}

/// Without the alias the parent still reads Helm's service and fails (same receipt, exit 1).
#[test]
fn without_an_exported_alias_the_parent_reads_the_initial_service() -> eyre::Result<()> {
    assert_helm_verdicts(
        &release_alias_schema()?,
        &[("no export", child_export(false))],
        false,
    )
}

/// The longhorn image line: the registry is the first truthy of the values registry, a helper's
/// text and a component registry, printed under `with`. A list registry is chosen and prints as
/// `[map[]]/`, which Helm's YAML parse rejects (receipt
/// `transfer/receipts-lanec3/coalesce-helper-text`); printed without `with` the line is rejected.
#[test]
fn a_coalesced_list_behind_a_helper_text_operand_is_rejected() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                global:
                  imageRegistry: \"\"
                private: \"\"
                image:
                  registry: \"\"
            "},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "law.url" -}}
                {{- if .Values.private -}}
                {{- .Values.private -}}
                {{- end -}}
                {{- end -}}
            "#},
        ),
        (
            "templates/d.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                data:
                  image: {{ with (coalesce .Values.global.imageRegistry (include "law.url" .) .Values.image.registry) }}{{ . }}/{{ end }}x
            "#},
        ),
    ])?;
    let document = |registry: Value| json!({"global": {"imageRegistry": registry}, "private": "", "image": {"registry": ""}});
    assert_helm_verdicts(&schema, &[("list", document(json!([{}])))], false)?;
    assert_helm_verdicts(&schema, &[("string", document(json!("reg.example")))], true)
}

const INITIAL_SERVICE_FAILS: &str =
    "{{ if eq .Release.Service \"Helm\" }}{{ fail \"initial service\" }}{{ end }}\n";

/// Helm executes every non-partial template, `templates/z.tpl` included, even when it emits
/// nothing; it runs before `templates/a.yaml`, so its write reaches the read (receipt
/// `transfer/receipts-lanec3/unscheduled-tpl`, exit 0).
#[test]
fn an_unscheduled_template_write_reaches_a_later_read() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: 1\n"),
        (
            "templates/z.tpl",
            "{{- $_ := set .Release \"Service\" \"changed\" -}}\n",
        ),
        (
            "templates/a.yaml",
            &[INITIAL_SERVICE_FAILS, CONFIG_MAP].concat(),
        ),
    ])?;
    assert_helm_verdicts(&schema, &[("defaults", json!({"x": 1}))], true)
}

/// A test template runs first (deeper path), so its write reaches the read: the intact chart
/// renders. With `templates/tests` removed, as `--exclude-tests` does (ADR 0052), the initial
/// Release service fails the render (receipt `transfer/receipts-lanec3/unscheduled-test`, exit
/// 0; Helm 4.2.3 without the test directory: `initial service`).
#[test]
fn a_test_template_write_reaches_a_later_read_only_with_tests() -> eyre::Result<()> {
    let files: &[(&str, &str)] = &[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: 1\n"),
        (
            "templates/tests/t.yaml",
            indoc! {r#"
                {{- $_ := set .Release "Service" "changed" -}}
                apiVersion: v1
                kind: Pod
                metadata:
                  name: t
                  annotations:
                    helm.sh/hook: test
                spec:
                  containers:
                  - name: t
                    image: busybox
            "#},
        ),
        (
            "templates/a.yaml",
            &[INITIAL_SERVICE_FAILS, CONFIG_MAP].concat(),
        ),
    ];
    assert_test_scope_verdicts(files)
}

/// Helm's verdicts on a chart whose test templates make it render: it renders with them and
/// fails without them.
fn assert_test_scope_verdicts(files: &[(&str, &str)]) -> eyre::Result<()> {
    for (schema, renders) in [
        (law_schema_with_tests(files)?, true),
        (law_schema(files)?, false),
    ] {
        assert_helm_verdicts(&schema, &[("defaults", json!({"x": 1}))], renders)?;
    }
    Ok(())
}

/// Helm parses only a library chart's partials: the packaged library's `_helpers.tpl` defines the
/// helper that runs, not its `0.tpl`, so the write reaches the read through `$` and through
/// `.Subcharts.lib` (receipt `transfer/receipts-lanec3/library-shadow`, both exit 0).
#[test]
fn a_library_helper_is_the_partial_helm_parses() -> eyre::Result<()> {
    for packaged in [true, false] {
        let schema = library_shadow_schema(packaged)?;
        assert_helm_verdicts(
            &schema,
            &[
                ("root", json!({"via": "root"})),
                ("subcharts", json!({"via": "subcharts"})),
            ],
            true,
        )?;
    }
    Ok(())
}

fn library_shadow_schema(packaged: bool) -> eyre::Result<Value> {
    let library: &[(&str, &str)] = &[
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: lib
                version: 0.1.0
                type: library
            "},
        ),
        (
            "templates/_helpers.tpl",
            "{{- define \"lib.touch\" -}}{{- $_ := set .Release \"Service\" \"changed\" -}}{{- end -}}\n",
        ),
        (
            "templates/0.tpl",
            "{{- define \"lib.touch\" -}}{{- $_ := \"unchanged\" -}}{{- end -}}\n",
        ),
    ];
    let template = [
        r#"{{- if eq .Values.via "subcharts" }}{{ include "lib.touch" .Subcharts.lib }}{{ else }}{{ include "lib.touch" $ }}{{ end }}"#,
        "\n",
        INITIAL_SERVICE_FAILS,
        CONFIG_MAP,
    ]
    .concat();
    let mut files = vec![
        (
            "Chart.yaml".to_owned(),
            indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
                dependencies:
                  - name: lib
                    version: 0.1.0
            "}
            .to_owned(),
        ),
        ("values.yaml".to_owned(), "via: root\n".to_owned()),
        ("templates/a.yaml".to_owned(), template),
    ];
    let archived: Vec<_> = library
        .iter()
        .map(|(name, source)| (format!("lib/{name}"), *source))
        .collect();
    if !packaged {
        files.extend(
            library
                .iter()
                .map(|(name, source)| (format!("charts/lib/{name}"), (*source).to_owned())),
        );
    }
    let files: Vec<_> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let archived: Vec<_> = archived
        .iter()
        .map(|(path, source)| (path.as_str(), *source))
        .collect();
    if packaged {
        law_schema_with_archives(&files, &[("charts/lib-0.1.0.tgz", &archived)])
    } else {
        law_schema(&files)
    }
}

fn disabled_writer_schema() -> eyre::Result<Value> {
    let child: &[(&str, &str)] = &[
        (
            "child/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: child
                version: 0.1.0
            "},
        ),
        ("child/values.yaml", "{}\n"),
        (
            "child/templates/c.yaml",
            indoc! {"
                {{- $_ := set .Release \"Service\" \"changed\" -}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: child
            "},
        ),
    ];
    law_schema_with_archives(
        &[
            (
                "Chart.yaml",
                indoc! {"
                    apiVersion: v2
                    name: law
                    version: 0.1.0
                    dependencies:
                      - name: child
                        version: 0.1.0
                        condition: child.enabled
                "},
            ),
            (
                "values.yaml",
                indoc! {"
                child:
                  enabled: false
            "},
            ),
            (
                "templates/a.yaml",
                &[INITIAL_SERVICE_FAILS, CONFIG_MAP].concat(),
            ),
        ],
        &[("charts/child-0.1.0.tgz", child)],
    )
}

/// A conditionally disabled packaged dependency counts as a chart instance: when enabled, its
/// earlier write reaches the parent's read (receipt `transfer/receipts-lanec3/disabled-tgz-writer`,
/// enabled exit 0).
#[test]
fn an_enabled_packaged_writer_reaches_the_parent_read() -> eyre::Result<()> {
    assert_helm_verdicts(
        &disabled_writer_schema()?,
        &[("enabled", json!({"child": {"enabled": true, "global": {}}}))],
        true,
    )
}

/// Disabled, the parent alone renders and reads the initial service (same receipt, exit 1).
#[test]
fn a_disabled_packaged_writer_leaves_the_initial_service() -> eyre::Result<()> {
    assert_helm_verdicts(
        &disabled_writer_schema()?,
        &[(
            "disabled",
            json!({"child": {"enabled": false, "global": {}}}),
        )],
        false,
    )
}

/// `trimPrefix` edits the whole text: an affix crossing the selected first part `%!` removes what
/// would otherwise be an invalid plain prefix (receipt `transfer/receipts-lanec3/trim-prefix-cross`,
/// both exit 0).
#[test]
fn a_whole_text_trim_prefix_crosses_the_first_part() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "c: false\n"),
        (
            "templates/d.yaml",
            &[
                CONFIG_MAP,
                "data:\n",
                r#"  v: {{ printf "%s%s" (ternary "%!" "a" .Values.c) "x-rest" | trimPrefix "%!x" }}"#,
                "\n",
            ]
            .concat(),
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            ("selected", json!({"c": true})),
            ("other", json!({"c": false})),
        ],
        true,
    )
}

/// Sprig's `trunc` slices bytes: `trunc -2` keeps the last two bytes of `abé`, and `trunc 0`
/// empties a nonempty text (receipt `transfer/receipts-lanec3/trunc-bytes`, exit 0).
#[test]
fn truncation_follows_byte_widths() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: 1\n"),
        (
            "templates/d.yaml",
            &[
                r#"{{ if ne ("abé" | trunc -2) "é" }}{{ fail "negative trunc keeps the last two bytes" }}{{ end }}"#,
                r#"{{ if ne (printf "%s-" .Release.Name | trunc 0) "" }}{{ fail "trunc 0 empties a nonempty text" }}{{ end }}"#,
                "\n",
                CONFIG_MAP,
                "data:\n",
                r#"  a: "{{ "abé" | trunc -2 }}""#,
                "\n",
                r#"  b: "{{ printf "%s-" .Release.Name | trunc 0 }}""#,
                "\n",
            ]
            .concat(),
        ),
    ])?;
    assert_helm_verdicts(&schema, &[("defaults", json!({"x": 1}))], true)
}

/// Helm parses every template of the render, test hooks included, and the shallower
/// `templates/tests/_touch.tpl` redefines the helper after `templates/deep/nested/_touch.tpl`:
/// the intact chart renders. With `templates/tests` removed, as `--exclude-tests` does (ADR
/// 0052), the no-op helper runs and the initial Release service fails the render (receipt
/// `transfer/receipts-lanec3/test-partial-shadow`, exit 0; Helm 4.2.3 without the test
/// directory: `initial service`).
#[test]
fn a_test_partial_defines_the_helper_only_with_tests() -> eyre::Result<()> {
    let files: &[(&str, &str)] = &[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: 1\n"),
        (
            "templates/deep/nested/_touch.tpl",
            "{{- define \"touch\" -}}{{- end -}}\n",
        ),
        (
            "templates/tests/_touch.tpl",
            "{{- define \"touch\" -}}{{- $_ := set .Release \"Service\" \"changed\" -}}{{- end -}}\n",
        ),
        (
            "templates/a.yaml",
            &[
                "{{- include \"touch\" . }}\n",
                INITIAL_SERVICE_FAILS,
                CONFIG_MAP,
            ]
            .concat(),
        ),
    ];
    assert_test_scope_verdicts(files)
}

/// A library partial whose name is not UTF-8 still defines the helper Helm runs: Helm parses
/// `templates/_touch-\xff.tpl` after the deeper no-op, so its write reaches the read (receipt
/// `transfer/receipts-lanec3/library-bytes-partial`, exit 0).
#[test]
fn a_library_partial_with_a_byte_name_keeps_release_shared() -> eyre::Result<()> {
    let library: ArchiveEntries<'_> = vec![
        (
            b"lib/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: lib
                version: 0.1.0
                type: library
            "},
        ),
        (
            b"lib/templates/deep/nested/_touch.tpl",
            "{{- define \"lib.touch\" -}}{{- end -}}\n",
        ),
        (
            b"lib/templates/_touch-\xff.tpl",
            "{{- define \"lib.touch\" -}}{{- $_ := set .Release \"Service\" \"changed\" -}}{{- end -}}\n",
        ),
    ];
    let schema = law_schema_with_byte_archives(
        &[
            (
                "Chart.yaml",
                indoc! {"
                    apiVersion: v2
                    name: law
                    version: 0.1.0
                    dependencies:
                      - name: lib
                        version: 0.1.0
                "},
            ),
            ("values.yaml", "x: 1\n"),
            (
                "templates/a.yaml",
                &[
                    "{{- include \"lib.touch\" . }}\n",
                    INITIAL_SERVICE_FAILS,
                    CONFIG_MAP,
                ]
                .concat(),
            ),
        ],
        &[("charts/lib-0.1.0.tgz", library)],
    )?;
    assert_helm_verdicts(&schema, &[("defaults", json!({"x": 1}))], true)
}

/// The acceptance controls of the release-name peer laws hold without the initial Release: a
/// labels map and falsy values render whatever the name is.
#[test]
fn release_name_peers_keep_the_splice_acceptances() -> eyre::Result<()> {
    for entries in [
        indoc! {"
            helm.sh/chart: law
            instance: {{ .Release.Name | quote }}"},
        indoc! {"
            helm.sh/chart: law
            name: {{ .Release.Name | trunc 63 | trimSuffix \"-\" }}"},
        indoc! {"
            helm.sh/chart: law
            name: \"{{ printf \"%s-%s\" .Release.Name .Chart.Name | trunc 63 | trimSuffix \"-\" }}\""},
    ] {
        let schema = spliced_labels_schema("commonLabels: {}\n", entries)?;
        assert_labels_splice_acceptances(&schema, &json!({}))?;
    }
    assert_labels_splice_acceptances(&release_fullname_schema()?, &json!({"nameOverride": ""}))
}

/// `trunc 3` splits `é` in `{{é`: `toYamlPretty` spells the invalid string `!!binary e3vD`, which
/// erases the opener, while `toYaml` encodes through JSON and keeps it (receipt
/// `transfer/receipts-lanec3/split-rune-yaml`: `pretty-split` and `plain-none` exit 0,
/// `plain-split` exit 1).
#[test]
fn a_split_rune_keeps_an_opener_only_through_to_yaml() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
            code: abc
            encoder: pretty
        "},
        ),
        (
            "templates/c.yaml",
            indoc! {r#"
                {{- if eq .Values.encoder "pretty" }}
                {{- if contains "{{" (toYamlPretty (trunc 3 .Values.code)) }}{{ fail "pretty opener" }}{{ end }}
                {{- else }}
                {{- if contains "{{" (toYaml (trunc 3 .Values.code)) }}{{ fail "plain opener" }}{{ end }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            ("pretty-split", json!({"code": "{{é", "encoder": "pretty"})),
            ("plain-none", json!({"code": "abc", "encoder": "plain"})),
        ],
        true,
    )
}

/// The `toYaml` control of [`a_split_rune_keeps_an_opener_only_through_to_yaml`]: the opener a
/// truncated input keeps through JSON encoding fails the render (same receipt, `plain-split`).
#[test]
fn a_split_rune_opener_through_to_yaml_fails_the_render() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "code: abc\n"),
        (
            "templates/c.yaml",
            indoc! {r#"
                {{- if contains "{{" (toYaml (trunc 3 .Values.code)) }}{{ fail "plain opener" }}{{ end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
            "#},
        ),
    ])?;
    assert_helm_verdicts(&schema, &[("plain-split", json!({"code": "{{é"}))], false)
}

/// A body assignment `$item = $i` is not the range header's own: `$i` stays bound to each member,
/// so Helm 4.2.3 renders string members and fails `upper` on an integer member (receipts
/// `range-body-assignment/`).
#[test]
fn a_body_assignment_leaves_the_range_variable_bound() -> eyre::Result<()> {
    let schema = template_law_schema(
        "items: []\n",
        &[
            indoc! {r#"
                {{- range $i := .Values.items }}{{ $item := "" }}{{ $item = $i }}{{ $_ := upper $item }}{{ end }}
            "#},
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(&schema, &[("strings", json!({"items": ["a", "b"]}))], true)?;
    assert_helm_verdicts(
        &schema,
        &[("integer member", json!({"items": ["a", 7]}))],
        false,
    )
}

/// A later typed use: the field access aborts on a non-map `replicas`.
const REPLICAS_USE: &str = indoc! {"
    data:
      replicas: {{ .Values.replicas.count | quote }}
"};

/// A self-signed P-256 certificate and its key, base64-encoded PEM as `buildCustomCert` reads them.
const LAW_CERTIFICATE: &str = "LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS0tLS0tCk1JSUJVakNCK0tBREFnRUNBaFJlSHhjVWc4czFMbFpzdWo4a2l1WjQ3WVZOZlRBS0JnZ3Foa2pPUFFRREFqQU8KTVF3d0NnWURWUVFEREFOc1lYY3dJQmNOTWpZeE1UTXdNREl3TWpJM1doZ1BNakV5TmpFeE1EWXdNakF5TWpkYQpNQTR4RERBS0JnTlZCQU1NQTJ4aGR6QlpNQk1HQnlxR1NNNDlBZ0VHQ0NxR1NNNDlBd0VIQTBJQUJLMkpwSlZPCmF1S04rNFM4cTkxanU1bUljU3Jhb0pBWTBRYXRwcW5wbUZ3djNBRnN6bFNCa0tKbjdGMDkvWVJDMFBWbFhrU1MKaStvN2xweTh5b1UyYmt5ak1qQXdNQjBHQTFVZERnUVdCQlFVTk5RUTdjSEZhL2EwVnpJYTljQWhsWUJoS0RBUApCZ05WSFJNQkFmOEVCVEFEQVFIL01Bb0dDQ3FHU000OUJBTUNBMGtBTUVZQ0lRRElYMUxOSVlvOThCSG1oUjM5CjFhWGlocTlQZTRGaStNOHR4Z2xxRCtwdWJnSWhBTC9pOWsrTVVvUTZsUUxUYXdxMkNjUTFjaE91S2QyMVdzUlUKU2JuS1RaNFIKLS0tLS1FTkQgQ0VSVElGSUNBVEUtLS0tLQo=";
const LAW_CERTIFICATE_KEY: &str = "LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS0tCk1JR0hBZ0VBTUJNR0J5cUdTTTQ5QWdFR0NDcUdTTTQ5QXdFSEJHMHdhd0lCQVFRZ2dudzcyQ29qWitqYVB2UFgKbmg4QzdNMGlHQVVsSitaQU5XdFE4azFlQzlDaFJBTkNBQVN0aWFTVlRtcmlqZnVFdkt2ZFk3dVppSEVxMnFDUQpHTkVHcmFhcDZaaGNMOXdCYk01VWdaQ2laK3hkUGYyRVF0RDFaVjVFa292cU81YWN2TXFGTm01TQotLS0tLUVORCBQUklWQVRFIEtFWS0tLS0tCg==";

/// Sprig's `buildCustomCert` decodes two strings and writes nothing: a second call, on operands
/// a first call could otherwise have rewritten, leaves the values as they are (receipts
/// `transfer/receipts/pure-certificate/`).
#[test]
fn a_certificate_built_twice_writes_nothing() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {r#"
            tls:
              cert: ""
              key: ""
            replicas:
              count: 1
        "#},
        &[
            indoc! {"
                {{- if .Values.tls.cert }}{{ $_ := buildCustomCert .Values.tls.cert .Values.tls.key }}{{ end }}
                {{- if .Values.tls.cert }}{{ $_ := buildCustomCert .Values.tls.cert .Values.tls.key }}{{ end }}
            "},
            CONFIG_MAP,
            REPLICAS_USE,
        ],
        "",
    )?;
    let tls = json!({"cert": LAW_CERTIFICATE, "key": LAW_CERTIFICATE_KEY});
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"tls": {"cert": "", "key": ""}, "replicas": {"count": 1}}),
            ),
            ("certified", json!({"tls": tls, "replicas": {"count": 1}})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "string replicas",
                json!({"tls": {"cert": "", "key": ""}, "replicas": "x"}),
            ),
            (
                "certified string replicas",
                json!({"tls": tls, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// A program that repairs `replicas` before the later use reads it.
const REPAIRING_PROGRAM: &str = r#"{{ $_ := set .Values "replicas" (dict "count" 3) }}"#;

fn yaml_program_schema() -> eyre::Result<Value> {
    template_law_schema(
        indoc! {"
            labels: {}
            replicas:
              count: 1
        "},
        &[
            "{{- $_ := tpl (toYaml .Values.labels) $ }}\n",
            CONFIG_MAP,
            REPLICAS_USE,
        ],
        "",
    )
}

/// `toYaml` re-encodes the JSON of its operand (`sigs.k8s.io/yaml`), so the serialized program
/// holds an action exactly where a key or string of the operand holds `{{`; the analysis assumes
/// such a program writes nothing instead of erasing every later fact (ADR 0072 §5; receipts
/// `transfer/receipts/yaml-program/`).
#[test]
fn a_serialized_yaml_program_keeps_later_demands_under_its_assumption() -> eyre::Result<()> {
    let schema = yaml_program_schema()?;
    assert_helm_verdicts(
        &schema,
        &[
            ("defaults", json!({"labels": {}, "replicas": {"count": 1}})),
            (
                "labels",
                json!({"labels": {"a": "b"}, "replicas": {"count": 2}}),
            ),
            (
                "the program repairs replicas",
                json!({"labels": {"a": REPAIRING_PROGRAM}, "replicas": "x"}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("empty labels", json!({"labels": {}, "replicas": "x"})),
            (
                "plain labels",
                json!({"labels": {"a": "b"}, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// Two guarded serialized programs in sequence, as Bitnami's `common.tplvalues.render` runs them:
/// each is assumed to write nothing where its operand holds no `{{`, so the second guard stays
/// decidable and the later use keeps its demand (receipts `transfer/receipts/guarded-programs/`).
#[test]
fn sequential_guarded_yaml_programs_keep_later_demands() -> eyre::Result<()> {
    let schema = template_law_schema(
        indoc! {"
            common: {}
            pod: {}
            replicas:
              count: 1
        "},
        &[
            indoc! {r#"
                {{- if contains "{{" (toJson .Values.common) }}{{ $_ := tpl (toYaml .Values.common) $ }}{{ end }}
                {{- if contains "{{" (toJson .Values.pod) }}{{ $_ := tpl (toYaml .Values.pod) $ }}{{ end }}
            "#},
            CONFIG_MAP,
            REPLICAS_USE,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"common": {}, "pod": {}, "replicas": {"count": 1}}),
            ),
            (
                "the second program repairs replicas",
                json!({"common": {}, "pod": {"a": REPAIRING_PROGRAM}, "replicas": "x"}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty maps",
                json!({"common": {}, "pod": {}, "replicas": "x"}),
            ),
            (
                "plain maps",
                json!({"common": {"a": "b"}, "pod": {"c": "d"}, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// Bitnami's `common.tplvalues.merge`: a range over two members renders each through the guarded
/// program and merges the decoded maps into labels (receipts `transfer/receipts/merged-members/`).
#[test]
fn merged_rendered_range_members_keep_later_demands() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                common: {}
                pod: {}
                replicas:
                  count: 1
            "},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "render" -}}
                {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
                {{- if contains "{{" (toJson .value) }}
                {{- tpl $value .context }}
                {{- else }}
                {{- $value }}
                {{- end }}
                {{- end -}}
                {{- define "mergeall" -}}
                {{- $dst := dict -}}
                {{- range .values -}}
                {{- $dst = include "render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
                {{- end -}}
                {{ $dst | toYaml }}
                {{- end -}}
            "#},
        ),
        (
            "templates/cm.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: law
                  labels: {{- include "mergeall" (dict "values" (list .Values.common .Values.pod) "context" $) | nindent 4 }}
                data:
                  replicas: {{ .Values.replicas.count | quote }}
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"common": {}, "pod": {}, "replicas": {"count": 1}}),
            ),
            (
                "labels",
                json!({"common": {"a": "b"}, "pod": {"c": "d"}, "replicas": {"count": 2}}),
            ),
            (
                "the pod program repairs replicas",
                json!({"common": {}, "pod": {"a": REPAIRING_PROGRAM}, "replicas": "x"}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty maps",
                json!({"common": {}, "pod": {}, "replicas": "x"}),
            ),
            (
                "plain maps",
                json!({"common": {"a": "b"}, "pod": {"c": "d"}, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// Bitnami's `common.tplvalues.render` and `common.tplvalues.merge`, as the laws below call them.
const RENDER_HELPERS: &str = indoc! {r#"
                {{- define "render" -}}
                {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
                {{- if contains "{{" (toJson .value) }}
                {{- tpl $value .context }}
                {{- else }}
                {{- $value }}
                {{- end }}
                {{- end -}}
                {{- define "mergeall" -}}
                {{- $dst := dict -}}
                {{- range .values -}}
                {{- $dst = include "render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
                {{- end -}}
                {{ $dst | toYaml }}
                {{- end -}}
            "#};

fn merge_law_verdicts(template: &str) -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                common: {}
                pod: {}
                replicas:
                  count: 1
            "},
        ),
        ("templates/_helpers.tpl", RENDER_HELPERS),
        ("templates/cm.yaml", template),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"common": {}, "pod": {}, "replicas": {"count": 1}}),
            ),
            (
                "maps",
                json!({"common": {"a": "b"}, "pod": {"c": "d"}, "replicas": {"count": 2}}),
            ),
            (
                "the pod program repairs replicas",
                json!({"common": {}, "pod": {"a": REPAIRING_PROGRAM}, "replicas": "x"}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty maps",
                json!({"common": {}, "pod": {}, "replicas": "x"}),
            ),
            (
                "plain maps",
                json!({"common": {"a": "b"}, "pod": {"c": "d"}, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// A merged map's serialization holds an opener only where a merged layer's contents do; its
/// layers keep their sources, so the program over it is assumed to write nothing where none of
/// them holds `{{` (receipts `transfer/receipts/merged-program/`).
#[test]
fn a_program_over_merged_inputs_keeps_later_demands() -> eyre::Result<()> {
    merge_law_verdicts(indoc! {r"
        {{- $_ := tpl (toYaml (merge (dict) .Values.common .Values.pod)) $ }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          replicas: {{ .Values.replicas.count | quote }}
    "})
}

/// Bitnami renders the captured output of `common.tplvalues.merge` again: `fromYaml` decodes each
/// rendered member through the capture and choice that produced it, so the merged annotations
/// stay statable (receipts `transfer/receipts/rendered-merge/`).
#[test]
fn rendered_merged_annotations_keep_later_demands() -> eyre::Result<()> {
    merge_law_verdicts(indoc! {r#"
        {{- $annotations := include "mergeall" (dict "values" (list .Values.common .Values.pod) "context" .) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
          annotations: {{- include "render" (dict "value" $annotations "context" $) | nindent 4 }}
        data:
          replicas: {{ .Values.replicas.count | quote }}
    "#})
}

fn ranged_tpl_schema(defaults: &Value, writer: &str, reader: &str) -> eyre::Result<Value> {
    law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", &serde_json::to_string(defaults)?),
        ("templates/z.yaml", writer),
        ("templates/a.yaml", &format!("{reader}\n{CONFIG_MAP}")),
    ])
}

/// A 1-var ranged opaque `tpl` keeps the prior heap when empty and allows repair when non-empty
/// (Helm 4.2.3 receipts `transfer/helm-receipts/eck-*.log`).
#[test]
fn eck_stack_ranged_tpl_may_repair_a_later_member_host() -> eyre::Result<()> {
    let defaults = json!({"extraObjects": [], "agent": {"name": "default"}});
    let schema = ranged_tpl_schema(
        &defaults,
        "{{- range .Values.extraObjects }}{{ tpl . $ }}{{ end }}",
        "{{- $_ := .Values.agent.name -}}",
    )?;
    let repair = r#"{{ $_ := set .Values "agent" (dict "name" "repaired") }}"#;
    assert_helm_verdicts(
        &schema,
        &[
            ("defaults", defaults),
            (
                "executed write",
                json!({"extraObjects": [repair], "agent": 42}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("empty range", json!({"extraObjects": [], "agent": 42}))],
        false,
    )
}

/// Two sequential ranged opaque `tpl` loops each record their reach in the validity chain so
/// either non-empty loop may repair a later host while both empty still reject
/// (Helm 4.2.3 receipts `transfer/helm-receipts/fluent-*.log`).
#[test]
fn fluent_bit_ranged_tpl_may_repair_a_later_member_host() -> eyre::Result<()> {
    let defaults =
        json!({"config": {"upstream": {}, "extraFiles": {}}, "hotReload": {"enabled": false}});
    let schema = ranged_tpl_schema(
        &defaults,
        indoc! {"
            {{- range .Values.config.upstream }}{{ tpl . $ }}{{ end }}
            {{- range .Values.config.extraFiles }}{{ tpl . $ }}{{ end }}
        "},
        "{{- $_ := .Values.hotReload.enabled -}}",
    )?;
    let repair = r#"{{ $_ := set .Values "hotReload" (dict "enabled" true) }}"#;
    assert_helm_verdicts(
        &schema,
        &[
            ("defaults", defaults),
            (
                "first writer",
                json!({"config": {"upstream": {"a": repair}, "extraFiles": {}}, "hotReload": 42}),
            ),
            (
                "second writer",
                json!({"config": {"upstream": {}, "extraFiles": {"a": repair}}, "hotReload": 42}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "empty ranges",
            json!({"config": {"upstream": {}, "extraFiles": {}}, "hotReload": 42}),
        )],
        false,
    )
}

/// Opaque `tpl` passed a sub-map context (`.Values.scratch`) may repair members under `scratch`
/// when entered, leaves `scratch` intact when skipped, and cannot repair sibling `.Values.agent`
/// (Helm 4.2.3 receipts `transfer/helm-receipts/bounded-ranged-*.log`).
#[test]
fn opaque_tpl_writes_only_the_map_passed_as_its_context() -> eyre::Result<()> {
    let defaults = json!({
        "agent": {"name": "valid"},
        "scratch": {"agent": {"name": "valid"}},
        "programs": []
    });
    let schema = ranged_tpl_schema(
        &defaults,
        "{{- range .Values.programs }}{{ tpl . $.Values.scratch }}{{ end }}",
        "{{- $_ := .Values.agent.name -}}{{- $_ := .Values.scratch.agent.name -}}",
    )?;
    let repair = r#"{{ $_ := set . "agent" (dict "name" "repair") }}"#;
    assert_helm_verdicts(
        &schema,
        &[(
            "reachable member",
            json!({"agent": {"name": "valid"}, "scratch": {"agent": 42}, "programs": [repair]}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "unreachable sibling",
                json!({"agent": 42, "scratch": {"agent": 42}, "programs": [repair]}),
            ),
            (
                "empty range keeps scratch demand",
                json!({"agent": {"name": "valid"}, "scratch": {"agent": 42}, "programs": []}),
            ),
        ],
        false,
    )
}

/// Direct bounded `tpl .Values.note .Values.scratch` keeps the pre-call heap when `note` is
/// action-free, allows repair of `scratch` when `note` contains an action, and never shields
/// sibling `.Values.agent` (Helm 4.2.3 receipts `transfer/helm-receipts/bounded-direct-*.log`).
#[test]
fn bounded_tpl_keeps_pre_call_heap_when_program_is_action_free() -> eyre::Result<()> {
    let defaults = json!({
        "agent": {"name": "valid"},
        "scratch": {"agent": {"name": "valid"}},
        "note": "plain"
    });
    let schema = ranged_tpl_schema(
        &defaults,
        "{{- $_ := tpl .Values.note .Values.scratch -}}",
        "{{- $_ := .Values.agent.name -}}{{- $_ := .Values.scratch.agent.name -}}",
    )?;
    let repair = r#"{{ $_ := set . "agent" (dict "name" "repair") }}"#;
    assert_helm_verdicts(
        &schema,
        &[(
            "action repairs scratch",
            json!({"agent": {"name": "valid"}, "scratch": {"agent": 42}, "note": repair}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "plain note keeps scratch demand",
                json!({"agent": {"name": "valid"}, "scratch": {"agent": 42}, "note": "plain"}),
            ),
            (
                "action cannot repair sibling",
                json!({"agent": 42, "scratch": {"agent": 42}, "note": repair}),
            ),
        ],
        false,
    )
}

/// Bounded `tpl` against an isolated local `dict` cannot touch `.Values`, so later `.Values`
/// demands remain unconditionally enforced
/// (Helm 4.2.3 receipts `transfer/helm-receipts/bounded-readonly-*.log`).
#[test]
fn bounded_tpl_against_read_only_host_leaves_values_intact() -> eyre::Result<()> {
    let defaults = json!({"agent": {"name": "valid"}, "note": ""});
    let schema = ranged_tpl_schema(
        &defaults,
        r#"{{- $_ := tpl .Values.note (dict "k" "v") -}}"#,
        "{{- $_ := .Values.agent.name -}}",
    )?;
    let mutate = r#"{{ $_ := set . "x" 1 }}"#;
    assert_helm_verdicts(
        &schema,
        &[(
            "valid agent",
            json!({"agent": {"name": "valid"}, "note": mutate}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[("bad agent", json!({"agent": 42, "note": mutate}))],
        false,
    )
}

fn subchart_tpl_schema(child_values: &Value, child_writer: &str) -> eyre::Result<Value> {
    let child_chart = indoc! {"
        apiVersion: v2
        name: child
        version: 0.1.0
    "};
    let parent_chart = indoc! {"
        apiVersion: v2
        name: law
        version: 0.1.0
        dependencies:
          - name: child
            version: 0.1.0
    "};
    law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            &serde_json::to_string(&json!({
                "rootCfg": {"host": "a"},
                "child": child_values,
            }))?,
        ),
        (
            "templates/a.yaml",
            &format!("{{{{- $_ := .Values.rootCfg.host -}}}}\n{CONFIG_MAP}"),
        ),
        ("charts/child/Chart.yaml", child_chart),
        (
            "charts/child/values.yaml",
            &serde_json::to_string(child_values)?,
        ),
        ("charts/child/templates/z.yaml", child_writer),
        (
            "charts/child/templates/a.yaml",
            &format!("{{{{- $_ := .Values.cfg.port -}}}}\n{CONFIG_MAP}"),
        ),
    ])
}

/// Ranged and partial-reach opaque `tpl` inside a subchart scope their validity to the subchart's
/// own `.Values` instance without weakening parent `.Values` demands
/// (Helm 4.2.3 receipts `transfer/helm-receipts/subchart-*.log`).
#[test]
fn subchart_ranged_and_partial_opaque_tpl_scope_validity_to_subchart() -> eyre::Result<()> {
    let ranged_schema = subchart_tpl_schema(
        &json!({"enabled": true, "items": [], "cfg": {"port": 80}}),
        "{{- range .Values.items }}{{ tpl . $ }}{{ end }}",
    )?;
    let repair_child = r#"{{ $_ := set .Values "cfg" (dict "port" 8080) }}"#;
    assert_helm_verdicts(
        &ranged_schema,
        &[(
            "subchart ranged repair",
            json!({
                "child": {"enabled": true, "items": [repair_child], "cfg": 42},
                "rootCfg": {"host": "a"}
            }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &ranged_schema,
        &[
            (
                "subchart empty range rejects bad cfg",
                json!({
                    "child": {"enabled": true, "items": [], "cfg": 42},
                    "rootCfg": {"host": "a"}
                }),
            ),
            (
                "subchart repair does not shield parent rootCfg",
                json!({
                    "child": {"enabled": true, "items": [repair_child], "cfg": {"port": 80}},
                    "rootCfg": 42
                }),
            ),
        ],
        false,
    )?;

    let partial_schema = subchart_tpl_schema(
        &json!({"enabled": true, "raw": "", "cfg": {"port": 80}}),
        "{{- if .Values.enabled }}{{ tpl .Values.raw $ }}{{ end }}",
    )?;
    assert_helm_verdicts(
        &partial_schema,
        &[(
            "subchart enabled repair",
            json!({
                "child": {"enabled": true, "raw": repair_child, "cfg": 42},
                "rootCfg": {"host": "a"}
            }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &partial_schema,
        &[
            (
                "subchart disabled rejects bad cfg",
                json!({
                    "child": {"enabled": false, "raw": "", "cfg": 42},
                    "rootCfg": {"host": "a"}
                }),
            ),
            (
                "subchart enabled repair does not shield parent rootCfg",
                json!({
                    "child": {"enabled": true, "raw": repair_child, "cfg": {"port": 80}},
                    "rootCfg": 42
                }),
            ),
        ],
        false,
    )
}

/// `mergeOverwrite (deepCopy .Values.ann) ...` mutates only the fresh copy; even on the
/// non-map branch of `deepCopy`, parameter validation must not refine `InputNonMap` into a map
/// whose `origin.identity` aliases `.Values.ann` (Helm 4.2.3 verified).
#[test]
fn deep_copy_merge_overwrite_leaves_original_input_map_unmodified() -> eyre::Result<()> {
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                web: false
                trig: true
                ann: {}
                extra: {}
                replicas:
                  count: 1
            "},
        ),
        (
            "templates/z-web.yaml",
            indoc! {r#"
                {{- if .Values.web }}
                {{- $safe := dict "safe" "true" }}
                {{- $p := mergeOverwrite (deepCopy .Values.ann) $safe .Values.extra }}
                {{- $_ := tpl (toYaml $p) . }}
                {{- end }}
            "#},
        ),
        (
            "templates/a-trig.yaml",
            indoc! {"
                {{- if .Values.trig }}
                {{- if .Values.ann }}
                {{- $_ := tpl (toYaml .Values.ann) . }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: law
                data:
                  replicas: {{ .Values.replicas.count | quote }}
                {{- end }}
            "},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"web": false, "trig": true, "ann": {}, "extra": {}, "replicas": {"count": 1}}),
            ),
            (
                "repairing ann with web false",
                json!({
                    "web": false,
                    "trig": true,
                    "ann": {"a": REPAIRING_PROGRAM},
                    "extra": {},
                    "replicas": "x"
                }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty ann rejects bad replicas when web is false",
                json!({"web": false, "trig": true, "ann": {}, "extra": {}, "replicas": "x"}),
            ),
            (
                "plain scalar ann rejects bad replicas when web is false",
                json!({"web": false, "trig": true, "ann": "plain", "extra": {}, "replicas": "x"}),
            ),
        ],
        false,
    )
}

/// `mustDateModify (toString .Values.duration)` rejects every non-string whose Go `%v` spelling
/// is outside Go's `time.ParseDuration` grammar while keeping numeric `0` / `0.0` (which Go
/// formats as `"0"` and `ParseDuration` accepts). Backed by
/// `transfer/helm-receipts/textcap-tostring-duration/`.
#[test]
fn tostring_duration_parser_rejects_disjoint_non_strings_and_accepts_zero() -> eyre::Result<()> {
    let schema = template_law_schema(
        "duration: \"5m\"\n",
        &[
            "{{- $_ := now | mustDateModify (toString .Values.duration) }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("valid duration string", json!({"duration": "5m"})),
            ("zero string", json!({"duration": "0"})),
            ("integer zero", json!({"duration": 0})),
            ("float zero", json!({"duration": 0.0})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("missing", json!({})),
            ("null", json!({"duration": null})),
            ("empty string", json!({"duration": ""})),
            ("invalid string", json!({"duration": "abc"})),
            ("true", json!({"duration": true})),
            ("false", json!({"duration": false})),
            ("nonzero int", json!({"duration": 1})),
            ("nonzero float", json!({"duration": 1.5})),
            ("negative int", json!({"duration": -1})),
            ("empty list", json!({"duration": []})),
            ("nonempty list", json!({"duration": [1]})),
            ("empty map", json!({"duration": {}})),
            ("nonempty map", json!({"duration": {"a": 1}})),
        ],
        false,
    )
}

/// Cilium's `validateDuration` guards `mustDateModify (toString .)` behind `if .`: falsy values
/// take the `0s` fallback while truthy non-strings (booleans, non-zero numbers, non-empty
/// sequences and maps) abort. Backed by `transfer/helm-receipts/textcap-tostring-duration/`.
#[test]
fn validate_duration_helper_rejects_truthy_non_strings_and_accepts_falsy_and_valid()
-> eyre::Result<()> {
    let schema = template_law_schema(
        "duration: \"\"\n",
        &[
            CONFIG_MAP,
            indoc! {r#"
                data:
                  timeout: {{ include "validateDuration" .Values.duration | quote }}
            "#},
        ],
        indoc! {r#"
            {{- define "validateDuration" }}
            {{- if . }}
            {{- $_ := now | mustDateModify (toString .) }}
            {{- . }}
            {{- else -}}
            0s
            {{- end }}
            {{- end }}
        "#},
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("missing", json!({})),
            ("null", json!({"duration": null})),
            ("empty string", json!({"duration": ""})),
            ("false", json!({"duration": false})),
            ("zero int", json!({"duration": 0})),
            ("zero float", json!({"duration": 0.0})),
            ("empty list", json!({"duration": []})),
            ("empty map", json!({"duration": {}})),
            ("valid duration", json!({"duration": "5m"})),
            ("zero string", json!({"duration": "0"})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("bad string", json!({"duration": "bad"})),
            ("true", json!({"duration": true})),
            ("nonzero int", json!({"duration": 1})),
            ("nonzero float", json!({"duration": 1.5})),
            ("nonempty list", json!({"duration": [1]})),
            ("nonempty map", json!({"duration": {"a": 1}})),
        ],
        false,
    )
}

/// Helm 4.3.3 `mustToDuration` accepts numbers (seconds) and strings accepted by
/// `time.ParseDuration` or finite `strconv.ParseFloat`, and aborts on nil, booleans, arrays,
/// maps and invalid strings.
#[test]
fn helm_433_must_to_duration_enforces_direct_and_tostring_operands() -> eyre::Result<()> {
    let direct = template_law_schema(
        "duration: \"5m\"\n",
        &["{{- $_ := mustToDuration .Values.duration }}\n", CONFIG_MAP],
        "",
    )?;
    assert_helm_verdicts(
        &direct,
        &[
            ("duration string", json!({"duration": "5m"})),
            ("whitespace-padded duration", json!({"duration": " 1h30m "})),
            ("numeric string", json!({"duration": "2.5"})),
            ("underscored numeric string", json!({"duration": "1_000"})),
            ("hex float string", json!({"duration": "0x1p2"})),
            ("zero int", json!({"duration": 0})),
            ("positive int", json!({"duration": 30})),
            ("float", json!({"duration": 1.5})),
            ("negative float", json!({"duration": -0.5})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &direct,
        &[
            ("missing", json!({})),
            ("null", json!({"duration": null})),
            ("empty string", json!({"duration": ""})),
            ("bad string", json!({"duration": "1d"})),
            ("NaN string", json!({"duration": "NaN"})),
            ("Inf string", json!({"duration": "Inf"})),
            ("true", json!({"duration": true})),
            ("false", json!({"duration": false})),
            ("empty list", json!({"duration": []})),
            ("empty map", json!({"duration": {}})),
        ],
        false,
    )?;

    let via_tostring = template_law_schema(
        "duration: \"5m\"\n",
        &[
            "{{- $_ := mustToDuration (toString .Values.duration) }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &via_tostring,
        &[
            ("duration string", json!({"duration": "5m"})),
            ("int via toString", json!({"duration": 10})),
            ("float via toString", json!({"duration": 1.5})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &via_tostring,
        &[
            ("missing", json!({})),
            ("null", json!({"duration": null})),
            ("true", json!({"duration": true})),
            ("false", json!({"duration": false})),
            ("bad string", json!({"duration": "bad"})),
            ("list", json!({"duration": [1]})),
            ("map", json!({"duration": {"a": 1}})),
        ],
        false,
    )
}

/// Helm 4.3.3's ten non-aborting duration helpers plus chaining their `time.Duration` output into
/// `mustToDuration` accept every values shape (Helm returns 0 on invalid inputs).
#[test]
fn helm_433_non_aborting_duration_helpers_tolerate_every_value() -> eyre::Result<()> {
    let non_aborting = template_law_schema(
        indoc! {r#"
            d: "5m"
            m: "1m"
        "#},
        &[indoc! {r#"
                {{- $s := durationSeconds .Values.d -}}
                {{- $ms := durationMilliseconds .Values.d -}}
                {{- $us := durationMicroseconds .Values.d -}}
                {{- $ns := durationNanoseconds .Values.d -}}
                {{- $min := durationMinutes .Values.d -}}
                {{- $h := durationHours .Values.d -}}
                {{- $days := durationDays .Values.d -}}
                {{- $w := durationWeeks .Values.d -}}
                {{- $r := durationRoundTo .Values.d .Values.m -}}
                {{- $t := durationTruncateTo .Values.d .Values.m -}}
                {{- $_ := mustToDuration $r -}}
                {{- $_ := mustToDuration $t -}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: probe
                data:
                  s: {{ printf "%v:%v:%v:%v:%v:%v:%v:%v" $s $ms $us $ns $min $h $days $w | quote }}
            "#}],
        "",
    )?;
    assert_helm_verdicts(
        &non_aborting,
        &[
            ("valid strings", json!({"d": "5m", "m": "1m"})),
            ("missing", json!({})),
            ("nulls", json!({"d": null, "m": null})),
            ("booleans", json!({"d": true, "m": false})),
            ("bad strings", json!({"d": "bad", "m": "bad"})),
            ("collections", json!({"d": [1], "m": {"a": 1}})),
        ],
        true,
    )
}

/// `semver (toString .)` accepts numeric versions (`0`, `1`, `1.5`) and rejects nil, booleans,
/// arrays and objects; `urlParse (toString .)` keeps non-strings accepted. Backed by
/// `transfer/helm-receipts/textcap-tostring-parsers/`.
#[test]
fn tostring_semver_and_urlparse_follow_helm_non_string_semantics() -> eyre::Result<()> {
    let semver_schema = template_law_schema(
        "version: \"1.2.3\"\n",
        &[
            CONFIG_MAP,
            indoc! {r"
                data:
                  v: {{ (semver (toString .Values.version)).Original | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &semver_schema,
        &[
            ("semver string", json!({"version": "1.2.3"})),
            ("int 1", json!({"version": 1})),
            ("int 0", json!({"version": 0})),
            ("float 1.5", json!({"version": 1.5})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &semver_schema,
        &[
            ("missing", json!({})),
            ("null", json!({"version": null})),
            ("true", json!({"version": true})),
            ("false", json!({"version": false})),
            ("list", json!({"version": []})),
            ("map", json!({"version": {}})),
        ],
        false,
    )?;

    let url_schema = template_law_schema(
        "url: \"https://example.com\"\n",
        &[
            CONFIG_MAP,
            indoc! {r"
                data:
                  p: {{ (urlParse (toString .Values.url)).path | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &url_schema,
        &[
            ("url string", json!({"url": "https://example.com"})),
            ("null", json!({"url": null})),
            ("true", json!({"url": true})),
            ("int 0", json!({"url": 0})),
            ("list", json!({"url": []})),
            ("empty map", json!({"url": {}})),
        ],
        true,
    )
}

/// `regexMatch` over `toString` rejects non-string kinds proved disjoint (anchored `^[a-z]+$`),
/// while widening on nullable prefix (`^a?`) and unanchored (`[a-z]+`, which matches `"1e+06"`).
/// Backed by `transfer/helm-receipts/textcap-tostring-parsers/`.
#[test]
fn tostring_regex_match_rejects_disjoint_kinds_and_widens_nullable_unanchored() -> eyre::Result<()>
{
    let anchored = template_law_schema(
        "x: \"abc\"\n",
        &[
            "{{- if not (regexMatch \"^[a-z]+$\" (toString .Values.x)) }}{{ fail \"bad\" }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &anchored,
        &[
            ("letters", json!({"x": "abc"})),
            ("true", json!({"x": true})),
            ("false", json!({"x": false})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &anchored,
        &[
            ("missing", json!({})),
            ("null", json!({"x": null})),
            ("zero", json!({"x": 0})),
            ("one", json!({"x": 1})),
            ("list", json!({"x": []})),
            ("map", json!({"x": {"a": 1}})),
            ("digits", json!({"x": "123"})),
        ],
        false,
    )?;

    let nullable = template_law_schema(
        "x: \"abc\"\n",
        &[
            "{{- if not (regexMatch \"^a?\" (toString .Values.x)) }}{{ fail \"bad\" }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &nullable,
        &[
            ("null", json!({"x": null})),
            ("zero", json!({"x": 0})),
            ("list", json!({"x": []})),
            ("map", json!({"x": {}})),
            ("other string", json!({"x": "xyz"})),
        ],
        true,
    )?;

    let unanchored = template_law_schema(
        "x: \"abc\"\n",
        &[
            "{{- if not (regexMatch \"[a-z]+\" (toString .Values.x)) }}{{ fail \"bad\" }}{{- end }}\n",
            CONFIG_MAP,
        ],
        "",
    )?;
    assert_helm_verdicts(
        &unanchored,
        &[
            ("scientific notation number", json!({"x": 1_000_000})),
            ("list with letters", json!({"x": ["a"]})),
            ("empty map", json!({"x": {}})),
        ],
        true,
    )
}

fn provider_template_law_schema(
    values: &str,
    template: &[&str],
    helpers: &str,
) -> eyre::Result<Value> {
    let template = template.concat();
    let mut files = vec![
        ("Chart.yaml", CHART),
        ("values.yaml", values),
        ("templates/cm.yaml", template.as_str()),
    ];
    if !helpers.is_empty() {
        files.push(("templates/_helpers.tpl", helpers));
    }
    provider_law_schema(&files)
}

/// Multi-part YAML helpers decoded through `fromYaml` preserve structured fields, quoted strings,
/// nested `toYaml | indent` payloads, and exact YAML 1.1 plain-scalar boundaries (receipts in
/// `transfer/helm-receipts/textcap-fromyaml/` and `textcap-fromyaml-multipart/`).
#[test]
fn multipart_fromyaml_preserves_structured_fields_and_yaml_coercion_boundaries() -> eyre::Result<()>
{
    let helpers = indoc! {r#"
        {{- define "pod.cfg" -}}
        metadata:
          name: {{ .Values.name | quote }}
          label: "{{ .Values.label }}"
        spec:
          hostUsers: {{ .Values.hostUsers }}
        {{- if .Values.extra }}
          extra:
        {{ toYaml .Values.extra | indent 4 }}
        {{- end }}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            name: "app"
            label: "v1"
            hostUsers: true
            extra: {}
        "#},
        &[
            "{{- $cfg := include \"pod.cfg\" . | fromYaml -}}\n",
            indoc! {r"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: {{ $cfg.metadata.name | quote }}
                  labels:
                    app: {{ $cfg.metadata.label | quote }}
                spec:
                  hostUsers: {{ $cfg.spec.hostUsers }}
                  containers:
                    - name: c
                      image: busybox
            "},
            indoc! {r"
                ---
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: extra
                {{- if $cfg.spec.extra }}
                data:
                {{ toYaml $cfg.spec.extra | indent 2 }}
                {{- end }}
            "},
        ],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid defaults",
                json!({"name": "app", "label": "v1", "hostUsers": true, "extra": {"k": "v"}}),
            ),
            (
                "YAML 1.1 coercible string yes for hostUsers",
                json!({"name": "app", "label": "v1", "hostUsers": "yes", "extra": {}}),
            ),
            (
                "YAML-breaking string in plain scalar widens safely",
                json!({"name": "app", "label": "v1", "hostUsers": "x: y", "extra": {}}),
            ),
            (
                "numeric name quoted stays string",
                json!({"name": 42, "label": "v1", "hostUsers": false, "extra": {}}),
            ),
            (
                "empty extra omitted",
                json!({"name": "app", "label": "v1", "hostUsers": false, "extra": {}}),
            ),
            (
                "null hostUsers renders <no value> which Helm strips to null in final manifest",
                json!({"name": "app", "label": "v1", "hostUsers": null, "extra": {}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "non-string ConfigMap data value via toYaml|indent|fromYaml",
                json!({"name": "app", "label": "v1", "hostUsers": true, "extra": {"k": 7}}),
            ),
            (
                "integer hostUsers rejected by Pod boolean field",
                json!({"name": "app", "label": "v1", "hostUsers": 7, "extra": {}}),
            ),
            (
                "float hostUsers rejected by Pod boolean field",
                json!({"name": "app", "label": "v1", "hostUsers": 1.5, "extra": {}}),
            ),
        ],
        false,
    )
}

/// `pick` and `omit` distribute over `ValueNode::Select` produced by `fromYaml`, preserving
/// selected member sinks while discarding unselected members (receipts in
/// `transfer/helm-receipts/textcap-fromyaml-extra/`).
#[test]
fn pick_and_omit_over_fromyaml_preserve_selected_fields_and_discard_unselected() -> eyre::Result<()>
{
    let schema = provider_template_law_schema(
        indoc! {r"
            picked: {}
            omitted: {}
        "},
        &[indoc! {r#"
            {{- $p := pick (toYaml .Values.picked | fromYaml) "keep" -}}
            {{- $o := omit (toYaml .Values.omitted | fromYaml) "drop" -}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: select-map
              labels:
                {{- toYaml $p | nindent 4 }}
            data:
              {{- toYaml $o | nindent 2 }}
        "#}],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid picked and omitted maps",
                json!({"picked": {"keep": "ok", "other": {"nested": 1}}, "omitted": {"drop": 7, "stay": "ok"}}),
            ),
            ("empty maps", json!({"picked": {}, "omitted": {}})),
            (
                "empty collections at discarded keys",
                json!({"picked": {"other": []}, "omitted": {"drop": {}}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "selected key in pick reaches string label sink",
                json!({"picked": {"keep": {}}, "omitted": {}}),
            ),
            (
                "selected list in pick",
                json!({"picked": {"keep": []}, "omitted": {}}),
            ),
            (
                "selected number in pick",
                json!({"picked": {"keep": 7}, "omitted": {}}),
            ),
            (
                "retained Error member in omit",
                json!({"picked": {}, "omitted": {"Error": [], "drop": {}}}),
            ),
            (
                "retained key in omit reaches string ConfigMap data sink",
                json!({"picked": {}, "omitted": {"stay": 7}}),
            ),
        ],
        false,
    )
}

#[test]
fn enabling_a_guarded_print_cannot_restore_a_forbidden_default() -> eyre::Result<()> {
    let schema = provider_template_law_schema(
        indoc! {"
            enabled: false
            cpu: 100m
        "},
        &[indoc! {r#"
            {{- if and .Values.enabled .Values.cpu }}
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: worker
            spec:
              selector: {matchLabels: {app: worker}}
              template:
                metadata:
                  labels: {app: worker}
                spec:
                  containers:
                    - name: worker
                      image: nginx
                      resources:
                        {{- toYaml (dict "cpu" .Values.cpu) | nindent 12 }}
            {{- end }}
        "#}],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("off", json!({"enabled": false, "cpu": "100m"})),
            ("empty", json!({"enabled": true, "cpu": ""})),
            ("uncontained", json!({"enabled": true, "cpu": "\u{7f}"})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "enabled with shipped CPU",
            json!({"enabled": true, "cpu": "100m"}),
        )],
        false,
    )
}

#[test]
fn printed_service_name_keeps_the_shipped_input_to_the_digest() -> eyre::Result<()> {
    let schema = provider_template_law_schema(
        indoc! {"
            enabled: true
            x: Hello
        "},
        &[indoc! {r"
            {{- if .Values.enabled }}
            apiVersion: v1
            kind: Service
            metadata:
              name: {{ .Values.x | sha1sum | toYaml }}
            spec:
              ports: [{port: 80}]
            {{- end }}
        "}],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[("shipped name", json!({"enabled": true, "x": "Hello"}))],
        true,
    )
}

/// A name is judged by the text that is printed. After a change in between, `toYaml` prints
/// another string than the input, so only what the change leaves alone is the input's own.
#[test]
fn text_changed_before_to_yaml_leaves_its_input_free() -> eyre::Result<()> {
    for (metadata, valid, refused) in [
        (
            concat!('\n', "  name: {{ .Values.x | sha1sum | toYaml }}"),
            vec![json!("Hello"), json!("a".repeat(70))],
            vec![json!(5), json!({"a": 1})],
        ),
        (
            concat!('\n', "  name: {{ .Values.x | lower | toYaml }}"),
            vec![json!("Hello"), json!("true")],
            vec![json!(5), json!(["a"])],
        ),
        (
            concat!('\n', "  name: {{ .Values.x | lower | toYaml | quote }}"),
            vec![json!("Hello")],
            vec![json!(5)],
        ),
        (
            concat!('\n', "  name: {{ .Values.x | trunc 4 | toYaml }}"),
            vec![json!("good_name"), json!("a".repeat(70))],
            vec![json!(5)],
        ),
        (
            concat!(
                '\n',
                "  {{- dict \"name\" (.Values.x | sha1sum) | toYaml | nindent 2 }}"
            ),
            vec![json!("Hello"), json!("a".repeat(70))],
            vec![json!(5)],
        ),
        (
            concat!(
                '\n',
                "  {{- dict \"name\" (.Values.x | lower) | toYaml | nindent 2 }}"
            ),
            vec![json!("Hello"), json!("true")],
            vec![json!(5)],
        ),
        (
            concat!('\n', "  name: {{ .Values.x | toYaml }}"),
            vec![json!("hello"), json!("true")],
            vec![json!("Hello"), json!("a".repeat(70)), json!(5)],
        ),
        (
            concat!(
                '\n',
                "  {{- dict \"name\" .Values.x | toYaml | nindent 2 }}"
            ),
            vec![json!("hello")],
            vec![json!("Hello"), json!(5)],
        ),
    ] {
        let schema = provider_template_law_schema(
            "x: hello\n",
            &[
                indoc! {"
                    apiVersion: v1
                    kind: Service
                    metadata:"},
                metadata,
                indoc! {"

                    spec:
                      ports: [{port: 80}]
                "},
            ],
            "",
        )?;
        for (inputs, accepted) in [(valid, true), (refused, false)] {
            let cells = inputs
                .into_iter()
                .map(|x| (metadata, json!({"x": x})))
                .collect::<Vec<_>>();
            assert_helm_verdicts(&schema, &cells, accepted)?;
        }
    }
    Ok(())
}

fn printed_spec_schema(values: &str, template: &str, spec: &Value) -> eyre::Result<Value> {
    let crd = formatdoc! {"
        apiVersion: apiextensions.k8s.io/v1
        kind: CustomResourceDefinition
        metadata:
          name: samples.example.org
        spec:
          group: example.org
          names:
            kind: Sample
            plural: samples
          scope: Namespaced
          versions:
            - name: v1
              served: true
              storage: true
              schema:
                openAPIV3Schema:
                  type: object
                  properties:
                    spec: {spec}
    "};
    provider_law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", values),
        ("crds/sample.yaml", &crd),
        ("templates/sample.yaml", template),
    ])
}

#[test]
fn printed_free_member_accepts_truthy_maps_and_lists() -> eyre::Result<()> {
    for spec in [
        json!({"type": "object", "properties": {"keep": {}}, "additionalProperties": false}),
        json!({"type": "object", "additionalProperties": {}}),
    ] {
        let schema = printed_spec_schema(
            "fields: {}\n",
            indoc! {r#"
                {{- $p := pick (toYaml .Values.fields | fromYaml) "keep" -}}
                {{- if $p.keep }}
                apiVersion: example.org/v1
                kind: Sample
                metadata:
                  name: sample
                spec:
                  {{- toYaml $p | nindent 2 }}
                {{- end }}
            "#},
            &spec,
        )?;
        assert_helm_verdicts(
            &schema,
            &[
                ("map", json!({"fields": {"keep": {"name": 1}}})),
                ("list", json!({"fields": {"keep": ["ok"]}})),
            ],
            true,
        )?;
    }
    Ok(())
}

#[test]
fn printed_map_with_a_null_default_still_checks_its_other_fields() -> eyre::Result<()> {
    let schema = printed_spec_schema(
        indoc! {"
            enabled: true
            x: {mode: null}
        "},
        indoc! {r"
            {{- if .Values.enabled }}
            apiVersion: example.org/v1
            kind: Sample
            metadata:
              name: sample
            spec:
              {{- toYaml .Values.x | nindent 2 }}
            {{- end }}
        "},
        &json!({
            "type": "object",
            "properties": {"mode": {"type": "string"}, "other": {"type": "string"}},
            "additionalProperties": false
        }),
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("raw default", json!({"enabled": true, "x": {"mode": null}})),
            ("coalesced default", json!({"enabled": true, "x": {}})),
            ("skipped", json!({"enabled": false, "x": {"other": 7}})),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("wrong sibling", json!({"enabled": true, "x": {"other": 7}})),
            ("wrong mode", json!({"enabled": true, "x": {"mode": true}})),
        ],
        false,
    )
}

/// Double `toJson | fromJson` round-trips (`Base::DecodedInput`), `Datum::Text` values inside
/// serialized maps, and `mustFromJson` preserve source identity and demands (receipts in
/// `transfer/helm-receipts/textcap-fromjson/`).
#[test]
fn tojson_fromjson_and_decoded_input_roundtrip_preserve_text_and_nested_maps() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "json.roundtrip" -}}
        {{- $first := fromJson (toJson .) -}}
        {{- $picked := pick $first "cfg" "note" -}}
        {{- toJson $picked -}}
        {{- end -}}
        {{- define "note.helper" -}}
        {{- .Values.note -}}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            cfg: {}
            note: "ok"
            raw: {}
        "#},
        &[indoc! {r#"
            {{- $arg := dict "cfg" .Values.cfg "note" (include "note.helper" .) -}}
            {{- $decoded := include "json.roundtrip" $arg | fromJson -}}
            {{- if not (regexMatch "^[a-z]+$" $decoded.note) }}{{ fail "bad note" }}{{- end }}
            {{- $raw := mustFromJson (toJson .Values.raw) -}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: json-rt
              labels:
                note: {{ $decoded.note | quote }}
            data:
              {{- toYaml $decoded.cfg | nindent 2 }}
            ---
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: must-json
            {{- if kindIs "map" $raw }}
            data:
              {{- toYaml $raw | nindent 2 }}
            {{- end }}
        "#}],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid strings in cfg, note, raw",
                json!({"cfg": {"a": "x"}, "note": "ok", "raw": {"b": "y"}}),
            ),
            (
                "non-map raw skips map-guarded ConfigMap data",
                json!({"cfg": {}, "note": "ok", "raw": 42}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "non-string value in double-roundtripped cfg reaches ConfigMap data",
                json!({"cfg": {"a": 7}, "note": "ok", "raw": {}}),
            ),
            (
                "digits in note fail downstream regexMatch after toJson|fromJson",
                json!({"cfg": {}, "note": "123", "raw": {}}),
            ),
            (
                "non-string value in mustFromJson map reaches ConfigMap data",
                json!({"cfg": {}, "note": "ok", "raw": {"b": 7}}),
            ),
        ],
        false,
    )
}

/// `fromYamlArray`, `fromJsonArray`, and `toJson | fromYaml` match real Helm 4.2.3 nil, error-slice,
/// and merge-key semantics (receipts in `transfer/helm-receipts/textcap-fromyaml-extra/`).
#[test]
fn fromyaml_array_and_tojson_to_fromyaml_follow_helm_semantics() -> eyre::Result<()> {
    let schema = provider_template_law_schema(
        indoc! {r#"
            cfg: {}
            items:
              - "a"
        "#},
        &[indoc! {r#"
            {{- $fromJsonToYaml := toJson .Values.cfg | fromYaml -}}
            {{- $yamlArr := toYaml .Values.items | indent 2 | fromYamlArray -}}
            {{- if eq (len $yamlArr) 0 }}{{ fail "empty items" }}{{- end }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: yaml-extra
            data:
              {{- toYaml $fromJsonToYaml | nindent 2 }}
        "#}],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid cfg and non-empty items",
                json!({"cfg": {"k": "v"}, "items": ["a"]}),
            ),
            (
                "merge key in toJson|fromYaml widens safely",
                json!({"cfg": {"<<": {"k": "v"}, "k": "w"}, "items": ["a"]}),
            ),
            (
                "non-array scalar produces 1-element error slice in fromYamlArray (len == 1, does not fail)",
                json!({"cfg": {}, "items": 42}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "non-string ConfigMap value through toJson|fromYaml",
                json!({"cfg": {"k": 7}, "items": ["a"]}),
            ),
            (
                "null items decodes to [] in fromYamlArray and triggers len == 0 fail",
                json!({"cfg": {}, "items": null}),
            ),
        ],
        false,
    )
}

/// `trunc 63 | trimSuffix "-"` preserves the exact identity subdomain on ASCII strings of length
/// <= 63 not ending in `-` while widening longer strings (including a 70-char string with `-` at
/// byte 63) and `-`-terminated strings (`transfer/helm-receipts/textcap-text-transform/`).
#[test]
fn textcap4_text_transform_identity_subdomain_matches_helm() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "id.name" -}}
        {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            nameOverride: ""
        "#},
        &[indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ include "id.name" . }}
        "#}],
        helpers,
    )?;
    let long_with_dash = format!("{}-{}", "a".repeat(62), "b".repeat(7));
    assert_helm_verdicts(
        &schema,
        &[
            ("empty default", json!({"nameOverride": ""})),
            (
                "valid short override",
                json!({"nameOverride": "custom-app"}),
            ),
            (
                "70-char override with dash at byte 63 widens",
                json!({"nameOverride": long_with_dash}),
            ),
            ("trailing dash widens", json!({"nameOverride": "app-"})),
            (
                "64-char numeric string widens",
                json!({"nameOverride": "3".repeat(64)}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "short numeric string becomes YAML int in metadata.name",
                json!({"nameOverride": "3"}),
            ),
            (
                "short boolean string becomes YAML bool in metadata.name",
                json!({"nameOverride": "true"}),
            ),
        ],
        false,
    )
}

/// `printf "%s"` scalar diagnostics (`%!s(<nil>)`, `%!s(bool=...)`, `%!s(float64=...)`) and
/// `@`-containing plain scalars (`image@sha256:...`) keep YAML lexical state intact so downstream
/// manifest fields keep their Kubernetes constraints (`transfer/helm-receipts/textcap-plain-lexical/`).
#[test]
fn textcap4_printf_scalar_diagnostics_and_at_plain_scalar_keep_downstream_demands()
-> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "comp.name" -}}
        {{- printf "%s-%s" .Chart.Name .Values.component.name | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
        {{- define "img.ref" -}}
        {{- printf "%s@%s" .Values.image.repo .Values.image.digest -}}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            component:
              name: "worker"
            image:
              repo: "ghcr.io/example/app"
              digest: "sha256:abcdef0123456789"
            data: {}
        "#},
        &[indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ include "comp.name" . }}
              annotations:
                image: {{ include "img.ref" . }}
            data:
              {{- toYaml .Values.data | nindent 2 }}
        "#}],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid string values",
                json!({
                    "component": {"name": "worker"},
                    "image": {"repo": "ghcr.io/example/app", "digest": "sha256:abcdef0123456789"},
                    "data": {"k": "v"},
                }),
            ),
            (
                "nil component name renders %!s(<nil>) after prefix and stays valid plain YAML",
                json!({
                    "component": {"name": null},
                    "image": {"repo": "ghcr.io/example/app", "digest": "sha256:abcdef0123456789"},
                    "data": {"k": "v"},
                }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "downstream ConfigMap data rejects non-string even after printf %s and @ digest",
                json!({
                    "component": {"name": "worker"},
                    "image": {"repo": "ghcr.io/example/app", "digest": "sha256:abcdef0123456789"},
                    "data": {"k": 7},
                }),
            ),
            (
                "downstream ConfigMap data still rejects non-string when component.name is bool",
                json!({
                    "component": {"name": false},
                    "image": {"repo": "ghcr.io/example/app", "digest": "sha256:abcdef0123456789"},
                    "data": {"k": 7},
                }),
            ),
        ],
        false,
    )
}

/// An inline block pair value whose leading Go-formatted empty array closes into `FlowEnd` before
/// `:` (`url: []://example.com`) aborts Helm YAML parsing, whereas an empty map prints `map[]://...`
/// (`transfer/helm-receipts/textcap-text-transform/`).
#[test]
fn textcap4_flow_end_before_colon_rejects_empty_array_and_accepts_empty_map() -> eyre::Result<()> {
    let schema = provider_template_law_schema(
        indoc! {r#"
            protocol: "https"
        "#},
        &[indoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: proto-law
            data:
              url: {{ .Values.protocol }}://example.com
        "}],
        "",
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("string protocol", json!({"protocol": "https"})),
            (
                "empty map prints map[]://example.com",
                json!({"protocol": {}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty array prints []://example.com and aborts Helm",
                json!({"protocol": []}),
            ),
            (
                "array item prints [a]://example.com and aborts Helm",
                json!({"protocol": ["a"]}),
            ),
        ],
        false,
    )
}

/// An exhaustive inexact branch whose two arms expand to single-line dynamic plain words
/// (`printf "%s@%s"` vs `printf "%s:%s"` behind `substr`) collapses to one scalar hole whose
/// lexical transfer certifies the shared plain state, preserving downstream manifest demands and
/// rejecting invalid leading scalars (`transfer/helm-receipts/textcap-plain-lexical/`).
#[test]
fn textcap4_inexact_inline_plain_branch_preserves_downstream_demands() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "img.ref" -}}
        {{- if eq (substr 0 7 .tag) "sha256:" -}}
        {{- printf "%s@%s" .image .tag -}}
        {{- else -}}
        {{- printf "%s:%s" .image .tag -}}
        {{- end -}}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            app:
              image: "ghcr.io/example/app"
              tag: "v1.0.0"
              affinity: {}
        "#},
        &[indoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: img-law
            spec:
              containers:
                - name: app
                  image: {{ template "img.ref" .Values.app }}
              {{- with .Values.app.affinity }}
              affinity: {{ toYaml . | nindent 4 }}
              {{- end }}
        "#}],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "valid tag and empty affinity",
                json!({"app": {"image": "ghcr.io/example/app", "tag": "v1.0.0", "affinity": {}}}),
            ),
            (
                "valid sha256 digest and empty affinity",
                json!({"app": {"image": "ghcr.io/example/app", "tag": "sha256:abcdef0123", "affinity": {}}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "downstream affinity rejects boolean after inexact image template",
                json!({"app": {"image": "ghcr.io/example/app", "tag": "v1.0.0", "affinity": true}}),
            ),
            (
                "non-string image prints %!s(float64=...) at PlainStart on both arms and aborts Helm",
                json!({"app": {"image": 123, "tag": "v1.0.0", "affinity": {}}}),
            ),
        ],
        false,
    )
}

/// Nested `include` captures can carry leading/trailing whitespace that `repeated_capture`
/// omits from the preimage chain, so a `TextTransform` outside `Capture` must widen rather
/// than assume string identity (`transfer/helm-receipts/textcap-text-transform/nested_ws_replace.txt`).
#[test]
fn textcap4_nested_whitespace_include_before_text_transform_widens() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "inner" -}}{{- .Values.policy -}}{{- end -}}
        {{- define "outer_nl" }}
        {{ include "inner" . }}
        {{- end -}}
        {{- define "outer_sp" }} {{ include "inner" . }}{{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            policy: "IfNotPresent"
        "#},
        &[indoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: ws-law
            spec:
              containers:
                - name: nl
                  image: busybox
                  imagePullPolicy: {{ include "outer_nl" . | replace "\n" "Al" }}
                - name: sp
                  image: busybox
                  imagePullPolicy: {{ include "outer_sp" . | replace " " "Al" }}
        "#}],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "leading whitespace from outer include turns policy=ways into Always",
            json!({"policy": "ways"}),
        )],
        true,
    )
}

/// Chained whole-text edits (`trunc 63 | trimSuffix "-"`) over a `default (printf "%s-%s" ...)`
/// selector inside an inexact `if ne $name .Release.Name` branch must memoize `LexicalTransfers`
/// so the lexical budget never exhausts before certifying downstream Kubernetes fields
/// (`transfer/helm-receipts/textcap-text-transform/chained_trunc_trim_service.txt`).
#[test]
fn textcap4_chained_trunc_trim_over_printf_default_preserves_downstream_demands() -> eyre::Result<()>
{
    let helpers = indoc! {r#"
        {{- define "demo.fullname" -}}
        {{- if .Values.fullnameOverride -}}
        {{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
        {{- else -}}
        {{- $name := default (printf "%s-%s" .Values.cloudProvider .Chart.Name) .Values.nameOverride -}}
        {{- if ne $name .Release.Name -}}
        {{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
        {{- else -}}
        {{- printf "%s" $name | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
        {{- end -}}
        {{- end -}}
    "#};
    let schema = provider_template_law_schema(
        indoc! {r#"
            cloudProvider: "aws"
            nameOverride: ""
            fullnameOverride: ""
            service:
              servicePort: 8085
        "#},
        &[indoc! {r#"
            apiVersion: v1
            kind: Service
            metadata:
              name: {{ template "demo.fullname" . }}
            spec:
              ports:
                - port: {{ .Values.service.servicePort }}
                  protocol: TCP
        "#}],
        helpers,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "default fullname with valid integer port",
                json!({
                    "cloudProvider": "aws",
                    "nameOverride": "",
                    "fullnameOverride": "",
                    "service": {"servicePort": 8085}
                }),
            ),
            (
                "fullnameOverride with valid integer port",
                json!({
                    "cloudProvider": "aws",
                    "nameOverride": "",
                    "fullnameOverride": "custom",
                    "service": {"servicePort": 8085}
                }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "default fullname rejects non-integer Service port",
                json!({
                    "cloudProvider": "aws",
                    "nameOverride": "",
                    "fullnameOverride": "",
                    "service": {"servicePort": "bad"}
                }),
            ),
            (
                "fullnameOverride rejects non-integer Service port",
                json!({
                    "cloudProvider": "aws",
                    "nameOverride": "",
                    "fullnameOverride": "custom",
                    "service": {"servicePort": "bad"}
                }),
            ),
        ],
        false,
    )
}

const RANGE_BLOCK_SEQUENCE_DEPLOYMENT: &str = indoc! {r#"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: demo
    spec:
      selector:
        matchLabels:
          app: demo
      template:
        metadata:
          labels:
            app: demo
        spec:
          containers:
            - name: app
              image: busybox
              args:
                - {{ printf "--secure-port=%d" (int .Values.containerPort) }}
              {{- range .Values.defaultArgs }}
                - {{ . }}
              {{- end }}
          volumes:
            - name: tmp
              {{- toYaml .Values.tmpVolume | nindent 10 }}
"#};

/// Helm 4.2.3 receipts (`transfer/helm-receipts/textcap-repeat-lexical/receipts.txt`): a 1-var
/// `range` emitting single-line block-sequence items (`- {{ . }}`) preserves downstream sibling
/// Kubernetes fields both when the collection is empty and when every member stays lexically
/// closed inside its plain-scalar item, while widening when any member can break YAML or inject
/// sibling lines.
#[test]
fn range_block_sequence_preserves_downstream_provider_constraints_for_safe_members()
-> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                containerPort: 10250
                defaultArgs:
                  - --cert-dir=/tmp
                  - --kubelet-preferred-address-types=InternalIP,ExternalIP,Hostname
                  - --kubelet-use-node-status-port
                  - --metric-resolution=15s
                tmpVolume:
                  emptyDir: {}
            "},
        ),
        ("templates/deployment.yaml", RANGE_BLOCK_SEQUENCE_DEPLOYMENT),
    ])?;
    let default_args = json!([
        "--cert-dir=/tmp",
        "--kubelet-preferred-address-types=InternalIP,ExternalIP,Hostname",
        "--kubelet-use-node-status-port",
        "--metric-resolution=15s"
    ]);
    let doc = |args: &Value, vol: Value| json!({"containerPort": 10250, "defaultArgs": args, "tmpVolume": vol});
    assert_helm_verdicts(
        &schema,
        &[
            (
                "default safe flags",
                doc(&default_args, json!({"emptyDir": {}})),
            ),
            (
                "map of safe flags",
                doc(
                    &json!({"a": "--flag1", "b": "--flag2"}),
                    json!({"emptyDir": {}}),
                ),
            ),
            (
                "newline injection widens",
                doc(&json!(["a\n  volumes: []"]), json!({"emptyDir": {}})),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            ("int tmpVolume", doc(&default_args, json!(0))),
            ("empty-str tmpVolume", doc(&default_args, json!(""))),
            ("list tmpVolume", doc(&default_args, json!([]))),
            ("bool tmpVolume", doc(&default_args, json!(false))),
            ("coercible str tmpVolume", doc(&default_args, json!("3"))),
            (
                "map args float tmpVolume",
                doc(&json!({"a": "--flag1"}), json!(1.5)),
            ),
            ("empty args bool tmpVolume", doc(&json!([]), json!(true))),
        ],
        false,
    )
}

const QUOTED_RANGE_AND_TWO_VAR_DEPLOYMENT: &str = indoc! {"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: probe
    spec:
      selector:
        matchLabels:
          app: probe
      template:
        metadata:
          labels:
            app: probe
        spec:
          containers:
            - name: app
              image: busybox
              {{- if .Values.extraArgs }}
              args:
                {{- with .Values.extraArgs }}
                {{- range . }}
                - {{ . | quote }}
                {{- end }}
                {{- end }}
              {{- end }}
          volumes:
            - name: base
              emptyDir: {}
            {{- if .Values.extraVolumes }}
              {{- toYaml .Values.extraVolumes | nindent 8 }}
            {{- end }}
            {{- range $idx, $v := .Values.sources }}
            - name: src-{{ $idx }}
              {{- toYaml $v | nindent 10 }}
            {{- end }}
"};

/// Helm 4.2.3 receipts (`transfer/helm-receipts/textcap-repeat-lexical/quoted-and-twovar.txt`):
/// a 1-var `range` piping each member through `quote` (`- {{ . | quote }}`) lifts its lexical
/// transfer to collection-level guards without leaking wildcard paths into downstream sibling
/// fields, while a 2-var `range $idx, $v := .Values.sources` keeps rejecting scalar values.
#[test]
fn quoted_range_and_two_var_range_preserve_downstream_and_iterable_contracts() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                extraArgs: []
                extraVolumes: []
                sources: []
            "},
        ),
        (
            "templates/deployment.yaml",
            QUOTED_RANGE_AND_TWO_VAR_DEPLOYMENT,
        ),
    ])?;
    let valid_vol = json!([{"name": "v", "emptyDir": {}}]);
    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults",
                json!({"extraArgs": [], "extraVolumes": [], "sources": []}),
            ),
            (
                "quoted args + valid volumes",
                json!({"extraArgs": ["--flag"], "extraVolumes": valid_vol, "sources": []}),
            ),
            (
                "quoted multiline arg + valid volumes",
                json!({"extraArgs": ["a\nb"], "extraVolumes": valid_vol, "sources": []}),
            ),
            (
                "two-var map sources",
                json!({"extraArgs": [], "extraVolumes": [], "sources": {"a": {"emptyDir": {}}}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "empty args + invalid string extraVolumes",
                json!({"extraArgs": [], "extraVolumes": "3", "sources": []}),
            ),
            (
                "non-empty quoted args + invalid bool extraVolumes",
                json!({"extraArgs": ["--flag"], "extraVolumes": true, "sources": []}),
            ),
            (
                "two-var int zero sources",
                json!({"extraArgs": [], "extraVolumes": [], "sources": 0}),
            ),
            (
                "two-var bool sources",
                json!({"extraArgs": [], "extraVolumes": [], "sources": true}),
            ),
            (
                "two-var string sources",
                json!({"extraArgs": [], "extraVolumes": [], "sources": "3"}),
            ),
            (
                "two-var float sources",
                json!({"extraArgs": [], "extraVolumes": [], "sources": 1.5}),
            ),
        ],
        false,
    )
}

/// Real Helm v4.2.3 `helm lint`'s template rule (`LintCoalescedTwice`) and
/// `helm template --set sub.<key>=<val>` preserve nested `null` defaults inside
/// subchart tables (`daskhub`'s `dask-gateway.controller.image.pullPolicy: null`).
/// The generated schema must accept the preserved nested `null` while still
/// rejecting non-string non-null values (like `123` or `true`).
#[test]
fn umbrella_nested_subchart_null_default_stays_lint_accepted_while_rejecting_wrong_types()
-> eyre::Result<()> {
    let schema = provider_law_schema(&[
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: umbrella
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc! {"
                sub:
                  enabled: true
            "},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc! {"
                controller:
                  enabled: true
                  image:
                    pullPolicy:
            "},
        ),
        (
            "charts/sub/templates/deployment.yaml",
            indoc! {r"
                {{- if .Values.controller.enabled -}}
                apiVersion: apps/v1
                kind: Deployment
                metadata:
                  name: demo
                spec:
                  selector:
                    matchLabels:
                      app: demo
                  template:
                    metadata:
                      labels:
                        app: demo
                    spec:
                      containers:
                        - name: app
                          image: busybox
                          imagePullPolicy: {{ .Values.controller.image.pullPolicy }}
                {{- end }}
            "},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "coalesced defaults (pullPolicy deleted)",
                json!({"sub": {"enabled": true, "controller": {"enabled": true, "image": {}}}}),
            ),
            (
                "LintCoalescedTwice document (nested subchart pullPolicy: null preserved)",
                json!({"sub": {"enabled": true, "controller": {"enabled": true, "image": {"pullPolicy": null}}}}),
            ),
            (
                "explicit string pullPolicy",
                json!({"sub": {"enabled": true, "controller": {"enabled": true, "image": {"pullPolicy": "Always"}}}}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "integer pullPolicy rejected by K8s string contract",
                json!({"sub": {"enabled": true, "controller": {"enabled": true, "image": {"pullPolicy": 123}}}}),
            ),
            (
                "boolean pullPolicy rejected by K8s string contract",
                json!({"sub": {"enabled": true, "controller": {"enabled": true, "image": {"pullPolicy": true}}}}),
            ),
        ],
        false,
    )
}

/// Merging a conditional `fromYaml` profile and then `mustMergeOverwrite $defaults $.Values`
/// (with `$.Values._original = deepCopy $.Values`) must only widen key `_original`'s own aliases,
/// never the entire `$defaults` map. On the default branch where no profile is selected,
/// downstream reads of `.Values.global` still enforce `global` and `_internal_defaults_do_not_set`
/// demands (`transfer/helm-receipts/merge-semantics/mergeOverwrite_dst_direct.txt`).
#[test]
fn merge1_profile_overlay_with_nested_deepcopy_preserves_unwritten_keys() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                profile: ''
                _internal_defaults_do_not_set:
                  global:
                    replicas: 1
            "},
        ),
        (
            "templates/zzz_profile.yaml",
            indoc! {r#"
                {{- $defaults := $.Values._internal_defaults_do_not_set }}
                {{- $_ := unset $.Values "_internal_defaults_do_not_set" }}
                {{- $profile := dict }}
                {{- with $.Values.profile }}
                {{- $profile = ($.Files.Get (printf "files/profile-%s.yaml" .) | fromYaml) }}
                {{- end }}
                {{- if $profile }}
                {{- $_ := mustMergeOverwrite $defaults $profile }}
                {{- end }}
                {{- $_ := set $.Values "_original" (deepCopy $.Values) }}
                {{- $_ := set $ "Values" (mustMergeOverwrite $defaults $.Values) }}
            "#},
        ),
        (
            "templates/deploy.yaml",
            indoc! {"
                apiVersion: apps/v1
                kind: Deployment
                metadata:
                  name: demo
                spec:
                  replicas: {{ .Values.global.replicas }}
                  selector:
                    matchLabels:
                      app: demo
                  template:
                    metadata:
                      labels:
                        app: demo
                    spec:
                      containers:
                        - name: c
                          image: busybox
            "},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "default profile with valid integer replicas",
                json!({
                    "profile": "",
                    "_internal_defaults_do_not_set": {"global": {"replicas": 2}}
                }),
            ),
            (
                "user override of global.replicas",
                json!({
                    "profile": "",
                    "global": {"replicas": 3},
                    "_internal_defaults_do_not_set": {"global": {"replicas": 1}}
                }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "non-map _internal_defaults_do_not_set.global aborts selector",
                json!({
                    "profile": "",
                    "_internal_defaults_do_not_set": {"global": false}
                }),
            ),
            (
                "string replicas in default layer rejected by Deployment schema",
                json!({
                    "profile": "",
                    "_internal_defaults_do_not_set": {"global": {"replicas": "bad"}}
                }),
            ),
        ],
        false,
    )
}

/// Real Helm 4.2.3 `deepCopy` / `mustDeepCopy` aborts on untyped `nil` and `<no value>` (both
/// direct lookups and variables), while accepting every non-nil value (`false`, `0`, `""`, `[]`,
/// `{}`) and typed nil maps (`$m := merge $nilVar; deepCopy $m`)
/// (`transfer/helm-receipts/merge-semantics/deepCopy_direct.txt`, `deepCopy_var.txt`,
/// `mustDeepCopy_direct.txt`, `detailed-errors-and-edge-cases.txt`).
#[test]
fn merge1_deepcopy_aborts_on_untyped_nil_and_missing_but_accepts_non_nil_and_typed_nil_map()
-> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                direct: {}
                indirect: {}
                typedNilSource: null
            "},
        ),
        (
            "templates/cm.yaml",
            indoc! {r#"
                {{- $a := deepCopy .Values.direct }}
                {{- $v := .Values.indirect }}
                {{- $b := mustDeepCopy $v }}
                {{- $t := .Values.typedNilSource }}
                {{- $m := merge $t }}
                {{- $c := deepCopy $m }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: cm
                data:
                  ok: "yes"
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "maps and null typed-nil source succeed",
                json!({"direct": {}, "indirect": {}, "typedNilSource": null}),
            ),
            (
                "falsy non-nil scalars and empty slice succeed in deepCopy",
                json!({"direct": false, "indirect": "", "typedNilSource": null}),
            ),
            (
                "zero and empty array succeed in deepCopy",
                json!({"direct": 0, "indirect": []}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "direct null aborts deepCopy",
                json!({"direct": null, "indirect": {}}),
            ),
            ("direct missing aborts deepCopy", json!({"indirect": {}})),
            (
                "indirect null aborts mustDeepCopy",
                json!({"direct": {}, "indirect": null}),
            ),
            (
                "indirect missing aborts mustDeepCopy",
                json!({"direct": {}}),
            ),
        ],
        false,
    )
}

/// Merging a computed-key `dict` (`ObjectData::Widened`) into a map on one branch must push a
/// `MergeLayer` instead of widening the destination across all branches, and self-merge
/// `merge $d $d` is a no-op (`transfer/helm-receipts/merge-semantics/advanced-semantics.txt`).
#[test]
fn merge1_computed_key_dict_merge_and_self_merge_preserve_clean_branch() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                gpu:
                  enabled: false
                  key: nvidia.com/gpu
                  count: 1
                cfg:
                  port: 8080
            "},
        ),
        (
            "templates/svc.yaml",
            indoc! {"
                {{- $m := .Values.cfg }}
                {{- $_ := merge $m $m }}
                {{- if .Values.gpu.enabled }}
                {{- $g := dict .Values.gpu.key .Values.gpu.count }}
                {{- $m = merge $m $g }}
                {{- end }}
                apiVersion: v1
                kind: Service
                metadata:
                  name: svc
                spec:
                  ports:
                    - port: {{ $m.port }}
            "},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "gpu disabled with integer port",
            json!({"gpu": {"enabled": false, "key": "nvidia.com/gpu", "count": 1}, "cfg": {"port": 8080}}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "gpu disabled with string port rejected by Service schema",
            json!({"gpu": {"enabled": false, "key": "nvidia.com/gpu", "count": 1}, "cfg": {"port": "bad"}}),
        )],
        false,
    )
}

/// Merging an open `fromYaml` map into a fresh `dict` and then merging explicit keys (Bitnami's
/// `common.tplvalues.merge` shape) must not widen the destination object when a key's destination
/// arm is `Field::Unknown` with empty alias reach (`Remainder::Open`).
#[test]
fn merge1_open_fromyaml_then_explicit_merge_preserves_known_scalar_members() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                useDynamic: false
                rawYaml: 'k: v'
                port: 80
            "},
        ),
        (
            "templates/svc.yaml",
            indoc! {r#"
                {{- $dst := dict }}
                {{- if .Values.useDynamic }}
                {{- $parsed := tpl .Values.rawYaml . | fromYaml }}
                {{- $dst = merge $dst $parsed }}
                {{- end }}
                {{- $defaults := dict "port" .Values.port "nested" (dict "a" 1) }}
                {{- $dst = merge $dst $defaults }}
                apiVersion: v1
                kind: Service
                metadata:
                  name: svc
                spec:
                  ports:
                    - port: {{ $dst.port }}
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "non-dynamic branch with integer port",
            json!({"useDynamic": false, "rawYaml": "k: v", "port": 80}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "non-dynamic branch with string port rejected by Service schema",
            json!({"useDynamic": false, "rawYaml": "k: v", "port": "bad"}),
        )],
        false,
    )
}

/// Chaining multiple conditional `merge` calls on a `default dict` destination followed by
/// `deepCopy` (ollama's `deployment.yaml` GPU limit chain) must only widen the merge destination
/// on call-alternative overflow and never invalidate unrelated `.Values` siblings.
#[test]
fn merge1_chained_conditional_merges_and_deepcopy_preserve_unrelated_siblings() -> eyre::Result<()>
{
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                gpu:
                  a: false
                  b: false
                  c: false
                  d: false
                  key: nvidia.com/gpu
                  count: 1
                resources:
                  limits: {}
                service:
                  port: 8080
            "},
        ),
        (
            "templates/all.yaml",
            indoc! {r#"
                {{- $limits := .Values.resources.limits | default dict }}
                {{- if .Values.gpu.a }}
                {{- $limits = merge $limits (dict .Values.gpu.key .Values.gpu.count) }}
                {{- end }}
                {{- if .Values.gpu.b }}
                {{- $limits = merge $limits (dict "amd.com/gpu" 1) }}
                {{- end }}
                {{- if .Values.gpu.c }}
                {{- $limits = merge $limits (dict "intel.com/gpu" 1) }}
                {{- end }}
                {{- if .Values.gpu.d }}
                {{- $limits = merge $limits (dict "habana.ai/gaudi" 1) }}
                {{- end }}
                {{- $res := mergeOverwrite (deepCopy .Values.resources) (dict "limits" $limits) }}
                apiVersion: v1
                kind: Service
                metadata:
                  name: svc
                spec:
                  ports:
                    - port: {{ .Values.service.port }}
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "valid integer service port",
            json!({
                "gpu": {"a": false, "b": false, "c": false, "d": false, "key": "nvidia.com/gpu", "count": 1},
                "resources": {"limits": {}},
                "service": {"port": 8080}
            }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "string service port rejected by Service schema despite chained merges",
            json!({
                "gpu": {"a": false, "b": false, "c": false, "d": false, "key": "nvidia.com/gpu", "count": 1},
                "resources": {"limits": {}},
                "service": {"port": "bad"}
            }),
        )],
        false,
    )
}

/// An inexact `contains "{{"` branch where both arms produce the same `toYaml` mapping skeleton
/// (Bitnami's `common.tplvalues.merge` / `common.tplvalues.render` pattern) must preserve
/// `unknown = False` across `SpellingTransfer::choice` so repeated `toYaml` blocks do not
/// overflow `LayoutContexts` and erase downstream manifest constraints.
#[test]
fn merge1_inexact_choice_of_identical_toyaml_preserves_yaml_layout() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                a:
                  k1: v1
                b:
                  k2: v2
                c:
                  k3: v3
                d:
                  k4: v4
                e:
                  k5: v5
                f:
                  k6: v6
                replicas: 2
            "},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "law.render" -}}
                {{- $dst := dict -}}
                {{- range .values -}}
                {{- $rendered := toYaml . -}}
                {{- if contains "{{" $rendered -}}
                {{- $rendered = tpl $rendered $.context -}}
                {{- end -}}
                {{- $dst = merge $dst ($rendered | fromYaml) -}}
                {{- end -}}
                {{- toYaml $dst -}}
                {{- end -}}
            "#},
        ),
        (
            "templates/deploy.yaml",
            indoc! {r#"
                apiVersion: apps/v1
                kind: Deployment
                metadata:
                  name: demo
                  labels:
                    {{- include "law.render" (dict "values" (list .Values.a (dict "app" "demo")) "context" $) | nindent 4 }}
                  annotations:
                    {{- include "law.render" (dict "values" (list .Values.b (dict "x" "1")) "context" $) | nindent 4 }}
                spec:
                  replicas: {{ .Values.replicas }}
                  selector:
                    matchLabels:
                      app: demo
                  template:
                    metadata:
                      labels:
                        {{- include "law.render" (dict "values" (list .Values.c (dict "app" "demo")) "context" $) | nindent 8 }}
                      annotations:
                        {{- include "law.render" (dict "values" (list .Values.d (dict "y" "2")) "context" $) | nindent 8 }}
                    spec:
                      nodeSelector:
                        {{- include "law.render" (dict "values" (list .Values.e (dict "os" "linux")) "context" $) | nindent 8 }}
                      containers:
                        - name: c
                          image: busybox
                          env:
                            - name: EXTRA
                              value: {{ include "law.render" (dict "values" (list .Values.f (dict "z" "3")) "context" $) | quote }}
            "#},
        ),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "plain maps with integer replicas",
            json!({
                "a": {"k1": "v1"}, "b": {"k2": "v2"}, "c": {"k3": "v3"},
                "d": {"k4": "v4"}, "e": {"k5": "v5"}, "f": {"k6": "v6"},
                "replicas": 2
            }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "plain maps with string replicas rejected by Deployment schema",
            json!({
                "a": {"k1": "v1"}, "b": {"k2": "v2"}, "c": {"k3": "v3"},
                "d": {"k4": "v4"}, "e": {"k5": "v5"}, "f": {"k6": "v6"},
                "replicas": "bad"
            }),
        )],
        false,
    )
}

/// Bitnami `common.tplvalues.merge` piped into `common.tplvalues.render` must keep `contains "{{"`
/// action-free certification so subsequent fields in the same template (openldap-stack-ha
/// `serviceaccount.yaml` `automountServiceAccountToken`) and later templates (mariadb-galera
/// `pdb.yaml` -> `extra-list.yaml`) do not lose placement or record a false `not(guard)` validity.
const BITNAMI_MERGE_HELPERS: &str = indoc! {r#"
    {{- define "common.tplvalues.render" -}}
    {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
    {{- if contains "{{" (toJson .value) }}
      {{- tpl $value .context }}
    {{- else }}
      {{- $value }}
    {{- end }}
    {{- end -}}
    {{- define "common.tplvalues.merge" -}}
    {{- $dst := dict -}}
    {{- range .values -}}
    {{- $dst = include "common.tplvalues.render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
    {{- end -}}
    {{ $dst | toYaml }}
    {{- end -}}
"#};

/// `merge` followed by `toYaml` + `common.tplvalues.render` must preserve action-freeness and
/// keep downstream field placements and later templates' range requirements intact.
#[test]
fn merge1_bitnami_merge_then_render_preserves_action_free_and_downstream_fields() -> eyre::Result<()>
{
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                serviceAccount:
                  create: true
                  annotations: {}
                  automountServiceAccountToken: false
                commonAnnotations: {}
                pdb:
                  create: true
                podLabels: {}
                commonLabels: {}
                extraDeploy: []
            "},
        ),
        ("templates/_helpers.tpl", BITNAMI_MERGE_HELPERS),
        (
            "templates/serviceaccount.yaml",
            indoc! {r#"
                {{- if .Values.serviceAccount.create -}}
                apiVersion: v1
                kind: ServiceAccount
                metadata:
                  name: demo
                  {{- if or .Values.serviceAccount.annotations .Values.commonAnnotations }}
                  {{- $annotations := include "common.tplvalues.merge" (dict "values" (list .Values.serviceAccount.annotations .Values.commonAnnotations) "context" .) }}
                  annotations: {{- include "common.tplvalues.render" (dict "value" $annotations "context" $) | nindent 4 }}
                  {{- end }}
                automountServiceAccountToken: {{ .Values.serviceAccount.automountServiceAccountToken }}
                {{- end -}}
            "#},
        ),
        (
            "templates/pdb.yaml",
            indoc! {r#"
                {{- if .Values.pdb.create }}
                apiVersion: policy/v1
                kind: PodDisruptionBudget
                metadata:
                  name: demo
                spec:
                  maxUnavailable: 1
                  {{- $podLabels := include "common.tplvalues.merge" (dict "values" (list .Values.podLabels .Values.commonLabels) "context" .) }}
                  selector:
                    matchLabels:
                      {{- merge (pick (include "common.tplvalues.render" (dict "value" $podLabels "context" $) | fromYaml) "app") (dict "app" "demo") | toYaml | nindent 6 }}
                {{- end }}
            "#},
        ),
        (
            "templates/extra.yaml",
            indoc! {r#"
                {{- range .Values.extraDeploy }}
                ---
                {{ include "common.tplvalues.render" (dict "value" . "context" $) }}
                {{- end }}
            "#},
        ),
    ])?;
    let base = |annotations: Value, token: Value, extra: Value| {
        json!({
            "serviceAccount": {"create": true, "annotations": annotations, "automountServiceAccountToken": token},
            "commonAnnotations": {},
            "pdb": {"create": true},
            "podLabels": {},
            "commonLabels": {},
            "extraDeploy": extra
        })
    };
    assert_helm_verdicts(
        &schema,
        &[(
            "defaults render cleanly",
            base(json!({}), json!(false), json!([])),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "non-bool automountServiceAccountToken rejected by ServiceAccount schema",
                base(json!({}), json!("bad"), json!([])),
            ),
            (
                "non-bool automountServiceAccountToken rejected even with action-free merged annotations",
                base(json!({"foo": "bar"}), json!("bad"), json!([])),
            ),
            (
                "false extraDeploy rejected by range even when pdb.create is true",
                base(json!({}), json!(false), json!(false)),
            ),
        ],
        false,
    )
}

/// Many earlier templates establishing survival guards must not bloat or drop a later template's
/// YAML lexical parse failure proof (Helm 4.2.3 receipt in
/// `transfer/helm-receipts/merge-semantics/merge1-survival-isolation.txt`).
#[test]
fn merge1_earlier_file_survivals_do_not_drop_later_yaml_failure_proofs() -> eyre::Result<()> {
    let mut values = String::from("name: ok\n");
    let mut owned_files = Vec::new();
    for index in 0..24 {
        let _ = writeln!(values, "g{index}: false\np{index}: ok");
        let path = format!("templates/z{index:02}.yaml");
        let source = formatdoc! {r#"
            {{{{- if .Values.g{index} }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: "{{{{ .Values.p{index} }}}}"
            {{{{- end }}}}
        "#};
        owned_files.push((path, source));
    }
    let later = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
          labels:
            app.kubernetes.io/component: {{ .Values.name }}
    "};
    let mut files: Vec<(&str, &str)> = vec![
        ("Chart.yaml", CHART),
        ("values.yaml", values.as_str()),
        ("templates/a-later.yaml", later),
    ];
    for (path, source) in &owned_files {
        files.push((path.as_str(), source.as_str()));
    }
    let schema = law_schema(&files)?;
    let mut base = serde_json::Map::new();
    base.insert("name".to_owned(), json!("ok"));
    for index in 0..24 {
        base.insert(format!("g{index}"), json!(false));
        base.insert(format!("p{index}"), json!("ok"));
    }
    let mut bad = base.clone();
    bad.insert("name".to_owned(), json!([{}]));
    assert_helm_verdicts(
        &schema,
        &[("valid plain label scalar", Value::Object(base))],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "sequence containing map breaks YAML flow syntax",
            Value::Object(bad),
        )],
        false,
    )
}

/// Real Helm 4.2.3 (`sigs.k8s.io/yaml` + `go.yaml.in/yaml/v2`) applies YAML 1.1 scalar coercion
/// to unquoted mapping keys too: `yes:` decodes to `"true"`, `010:` to `"8"`, while quoted
/// `"yes":` / `'yes':` stays `"yes"`. A schema must neither falsely assert `hasKey $m "yes"` on
/// an unquoted `yes:` key nor miss constraints routed through `index $m "true"` / `index $m "8"`.
#[test]
fn merge1_fix_from_yaml_coerces_unquoted_yaml11_mapping_keys() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "demo.cfg" -}}
        yes: {{ .Values.replicas }}
        010: {{ .Values.port }}
        'it''s': {{ .Values.label | quote }}
        {{- end -}}
    "#};
    let manifest = indoc! {r#"
        {{- $cfg := include "demo.cfg" . | fromYaml -}}
        {{- if hasKey $cfg "yes" -}}
        {{- fail "unquoted yes must coerce to true, not stay yes" -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          labels:
            app: {{ index $cfg "it's" | quote }}
        spec:
          replicas: {{ index $cfg "true" }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
                  ports:
                    - containerPort: {{ index $cfg "8" }}
    "#};
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                replicas: 1
                port: 80
                label: ok
            "},
        ),
        ("templates/_helpers.tpl", helpers),
        ("templates/deploy.yaml", manifest),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "valid values pass without false hasKey yes abort",
            json!({ "replicas": 2, "port": 8080, "label": "web" }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "boolean replicas routed via coerced true key is rejected",
                json!({ "replicas": true, "port": 8080, "label": "web" }),
            ),
            (
                "non-integer float port routed via octal 010 -> 8 key is rejected",
                json!({ "replicas": 2, "port": 1.5, "label": "web" }),
            ),
        ],
        false,
    )
}

/// Cross-type stringified-key collisions (`yes:` + `"true":` or `1:` + `"1":`) iterate a Go
/// `map[interface{}]interface{}` in nondeterministic order, and `null:` / `~:` keys return a
/// `fromYaml` error map; the decoder must widen rather than assert a fabricated key or winner.
#[test]
fn merge1_fix_from_yaml_widens_on_cross_type_key_collision_and_null_key() -> eyre::Result<()> {
    let collision_helpers = indoc! {r#"
        {{- define "demo.collide" -}}
        yes: 1
        "true": {{ .Values.x }}
        {{- end -}}
    "#};
    let collision_manifest = indoc! {r#"
        {{- $cfg := include "demo.collide" . | fromYaml -}}
        {{- if eq (toString (index $cfg "true")) "1" -}}
        {{- fail "boom" -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let collision_schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: 2\n"),
        ("templates/_helpers.tpl", collision_helpers),
        ("templates/cm.yaml", collision_manifest),
    ])?;
    assert_helm_verdicts(
        &collision_schema,
        &[(
            "nondeterministic bool/string key collision widens instead of rejecting",
            json!({ "x": 2 }),
        )],
        true,
    )?;

    let null_helpers = indoc! {r#"
        {{- define "demo.nullkey" -}}
        null: {{ .Values.x }}
        {{- end -}}
    "#};
    let null_manifest = indoc! {r#"
        {{- $cfg := include "demo.nullkey" . | fromYaml -}}
        {{- if hasKey $cfg "null" -}}
        {{- fail "real Helm rejects null keys instead of producing a literal null key" -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let null_schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "x: ok\n"),
        ("templates/_helpers.tpl", null_helpers),
        ("templates/cm.yaml", null_manifest),
    ])?;
    assert_helm_verdicts(
        &null_schema,
        &[(
            "null key does not falsely assert hasKey null",
            json!({ "x": "ok" }),
        )],
        true,
    )
}

/// Real Helm 4.2.3 `fromYaml` does not run `SplitManifests`: `---oops` at line start (either at
/// document start or mid-mapping) stays part of the key `"---oops"`, not a `---` separator that
/// strips the prefix into `"oops"` or splits the document.
#[test]
fn merge1_fix_from_yaml_keeps_dash_oops_as_mapping_key() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "demo.lead" -}}
        ---oops: {{ .Values.leadReplicas }}
        {{- end -}}
        {{- define "demo.mid" -}}
        a: 1
        ---oops: {{ .Values.midReplicas }}
        {{- end -}}
    "#};
    let manifest = indoc! {r#"
        {{- $lead := include "demo.lead" . | fromYaml -}}
        {{- $mid := include "demo.mid" . | fromYaml -}}
        {{- if or (hasKey $lead "oops") (hasKey $mid "oops") -}}
        {{- fail "---oops must not be stripped into oops" -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ index $lead "---oops" }}
          revisionHistoryLimit: {{ index $mid "---oops" }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
    "#};
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                leadReplicas: 1
                midReplicas: 2
            "},
        ),
        ("templates/_helpers.tpl", helpers),
        ("templates/deploy.yaml", manifest),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "valid replicas through ---oops keys pass without false oops abort",
            json!({ "leadReplicas": 3, "midReplicas": 5 }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[
            (
                "boolean leadReplicas via leading ---oops key is rejected",
                json!({ "leadReplicas": true, "midReplicas": 5 }),
            ),
            (
                "non-integer float midReplicas via mid-mapping ---oops key is rejected",
                json!({ "leadReplicas": 3, "midReplicas": 1.5 }),
            ),
        ],
        false,
    )
}

/// Real Helm 4.2.3 `fromYaml` reads only the first YAML document: a real `---` separator ends the
/// first document (ignoring later documents), a conditional first document that becomes empty lets
/// the second document become the first, and plain `---` / `...` values stay strings.
#[test]
fn merge1_fix_from_yaml_respects_document_boundaries_and_plain_dash_values() -> eyre::Result<()> {
    let multi_helpers = indoc! {r#"
        {{- define "demo.multi" -}}
        a: {{ .Values.replicas }}
        dashes: ---
        dots: ...
        ---
        b: {{ .Values.ignored }}
        {{- end -}}
    "#};
    let multi_manifest = indoc! {r#"
        {{- $multi := include "demo.multi" . | fromYaml -}}
        {{- if or (ne (toString (index $multi "dashes")) "---") (ne (toString (index $multi "dots")) "...") -}}
        {{- fail "plain --- and ... values must decode as strings" -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ index $multi "a" }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
    "#};
    let multi_schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                replicas: 1
                ignored: x
            "},
        ),
        ("templates/_helpers.tpl", multi_helpers),
        ("templates/deploy.yaml", multi_manifest),
    ])?;
    assert_helm_verdicts(
        &multi_schema,
        &[(
            "valid values ignore second document and decode plain --- / ... strings",
            json!({ "replicas": 2, "ignored": "anything" }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &multi_schema,
        &[(
            "boolean replicas in first document is rejected",
            json!({ "replicas": true, "ignored": "x" }),
        )],
        false,
    )
}

/// Real Helm 4.2.3 `fromYaml` promotes the second document when a conditional first document
/// renders empty, while ignoring the second document whenever the first document is non-empty.
#[test]
fn merge1_fix_from_yaml_promotes_second_document_when_first_is_empty() -> eyre::Result<()> {
    let opt_helpers = indoc! {r#"
        {{- define "demo.opt" -}}
        {{- if .Values.firstDoc }}
        a: 1
        {{- end }}
        ---
        b: {{ .Values.secondReplicas }}
        {{- end -}}
    "#};
    let opt_manifest = indoc! {r#"
        {{- $opt := include "demo.opt" . | fromYaml -}}
        {{- if and .Values.firstDoc (hasKey $opt "b") -}}
        {{- fail "firstDoc true must ignore second document" -}}
        {{- end -}}
        {{- if and (not .Values.firstDoc) (hasKey $opt "a") -}}
        {{- fail "firstDoc false must promote second document" -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          {{- if not .Values.firstDoc }}
          revisionHistoryLimit: {{ index $opt "b" }}
          {{- end }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
    "#};
    let opt_schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                firstDoc: true
                secondReplicas: 2
            "},
        ),
        ("templates/_helpers.tpl", opt_helpers),
        ("templates/deploy.yaml", opt_manifest),
    ])?;
    assert_helm_verdicts(
        &opt_schema,
        &[
            (
                "valid values with firstDoc true ignore second document",
                json!({ "firstDoc": true, "secondReplicas": "ignored" }),
            ),
            (
                "valid values with firstDoc false promote second document",
                json!({ "firstDoc": false, "secondReplicas": 4 }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &opt_schema,
        &[(
            "non-integer float secondReplicas when firstDoc false promotes doc 2 is rejected",
            json!({ "firstDoc": false, "secondReplicas": 1.5 }),
        )],
        false,
    )
}

/// Real Helm 4.2.3 receipts `sol_omit_splice` & `sol_cond_omit_splice`: an absent or
/// conditionally absent field in a serialized closed map emits no YAML key, so splicing `toYaml`
/// after an earlier literal key preserves that earlier key instead of deleting it.
#[test]
fn merge1_fix_closed_map_splice_preserves_earlier_keys_on_absent_fields() -> eyre::Result<()> {
    let omit_manifest = indoc! {r#"
        {{- $m := omit (dict "kept" "ignored" "other" .Values.sample) "kept" -}}
        {{- $d := printf "kept: original\n%s" (toYaml $m) | fromYaml -}}
        {{- if and .Values.stop (not (hasKey $d "kept")) -}}
          {{- fail "bad" -}}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let omit_schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                sample: ok
                stop: true
            "},
        ),
        ("templates/cm.yaml", omit_manifest),
    ])?;
    assert_helm_verdicts(
        &omit_schema,
        &[(
            "omitted key in spliced map preserves earlier literal key (Helm 4.2.3 exit 0)",
            json!({ "sample": "ok", "stop": true }),
        )],
        true,
    )?;

    let cond_manifest = indoc! {r#"
        {{- $m := dict "other" .Values.sample -}}
        {{- if .Values.override -}}
          {{- $_ := set $m "kept" "overridden" -}}
        {{- end -}}
        {{- $d := printf "kept: original\n%s" (toYaml $m) | fromYaml -}}
        {{- if and (not .Values.override) (ne (index $d "kept") "original") -}}
          {{- fail "conditional absent field must keep original" -}}
        {{- end }}
        {{- if and .Values.override (ne (index $d "kept") "overridden") -}}
          {{- fail "conditional present field must overwrite original" -}}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let cond_schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                sample: ok
                override: false
            "},
        ),
        ("templates/cm.yaml", cond_manifest),
    ])?;
    assert_helm_verdicts(
        &cond_schema,
        &[
            (
                "conditional absent arm keeps original key value",
                json!({ "sample": "ok", "override": false }),
            ),
            (
                "conditional present arm overwrites original key value",
                json!({ "sample": "ok", "override": true }),
            ),
        ],
        true,
    )
}

/// Real Helm 4.2.3 receipts `opus_y_key_default` & `opus_double_sep_empty`:
/// - unquoted `y:` coerces to `"true"`, so `$c.y | default 1` always renders `1` even for
///   `replicas: true`;
/// - leading `---\n---\na: ...` has an empty first document `{}`, so `$c.a | default 1` always
///   renders `1` even for `replicas: true`.
#[test]
fn merge1_fix_unquoted_y_key_and_double_leading_sep_do_not_falsely_reject() -> eyre::Result<()> {
    let y_tmpl = indoc! {r#"
        {{- define "cfg" -}}
        y: {{ .Values.replicas }}
        {{- end -}}
        {{- $c := include "cfg" . | fromYaml -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ $c.y | default 1 }}
    "#};
    let y_schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "replicas: 1\n"),
        ("templates/deploy.yaml", y_tmpl),
    ])?;
    assert_helm_verdicts(
        &y_schema,
        &[(
            "unquoted y key coerces to true so $c.y is nil and default 1 renders",
            json!({ "replicas": true }),
        )],
        true,
    )?;

    let sep_tmpl = indoc! {r#"
        {{- define "cfg" -}}
        ---
        ---
        a: {{ .Values.replicas }}
        {{- end -}}
        {{- $c := include "cfg" . | fromYaml -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ $c.a | default 1 }}
    "#};
    let sep_schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "replicas: 1\n"),
        ("templates/deploy.yaml", sep_tmpl),
    ])?;
    assert_helm_verdicts(
        &sep_schema,
        &[(
            "double leading --- leaves an empty first document so $c.a is nil",
            json!({ "replicas": true }),
        )],
        true,
    )
}

/// Double-quoted holes with no `.Values` inputs (such as `.Files.Get`) must not be asserted as
/// verbatim equal to the raw text, because YAML double-quoted decoding folds newlines and
/// interprets escapes.
#[test]
fn merge1_fix_quoted_hole_without_values_inputs_does_not_claim_verbatim_equality()
-> eyre::Result<()> {
    let manifest = indoc! {r#"
        {{- $raw := .Files.Get "data.txt" -}}
        {{- $cfg := printf "k: \"%s\"\n" $raw | fromYaml -}}
        {{- if and .Values.check (eq $cfg.k $raw) -}}
          {{- fail "folded newline must not falsely equal raw" -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        ("values.yaml", "check: true\n"),
        (
            "data.txt",
            indoc! {"
                line1
                line2
            "}
            .trim_end(),
        ),
        ("templates/cm.yaml", manifest),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "Files.Get inside double quotes folds newline in YAML so raw equality does not abort",
            json!({ "check": true }),
        )],
        true,
    )
}

/// Real Helm 4.2.3 receipt `item3_approx_lexical_guard`: when a layout's combined validity and
/// lexical-preservation guard contains an approximation (here from `.Files.Get` inside a quoted
/// scalar hole), the decoder must widen instead of falling back to bare `layout.condition` and
/// dropping the lexical-preservation proof.
#[test]
fn merge1_fix_approximate_validity_guard_widens_instead_of_dropping_preservation()
-> eyre::Result<()> {
    let manifest = indoc! {r#"
        {{- define "cfg" -}}
        b: 1
        a: "{{- if eq (.Files.Get "mode.txt") "raw" }}{{ .Values.raw }}{{- else }}ok{{- end }}"
        {{- end -}}
        {{- $c := include "cfg" . | fromYaml -}}
        {{- if and .Values.check (eq (toString $c.b) "1") -}}
          {{- fail "must not assume lexical preservation when guard is approximate" -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let schema = law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                raw: ok
                check: true
            "},
        ),
        ("mode.txt", "raw"),
        ("templates/cm.yaml", manifest),
    ])?;
    assert_helm_verdicts(
        &schema,
        &[(
            "quote-breaking raw value makes fromYaml fail into Error map so $c.b != 1 (Helm exit 0)",
            json!({ "raw": "\"\nb: 2\n#", "check": true }),
        )],
        true,
    )
}

#[test]
fn tc5_1_bitnami_regex_replace_release_name_certifies_fullname_plain_scalar_and_constraints()
-> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r#"
                nameOverride: ""
                fullnameOverride: ""
                port: 8080
            "#},
        ),
        (
            "templates/_helpers.tpl",
            indoc! {r#"
                {{- define "law.fullname" -}}
                {{- if .Values.fullnameOverride -}}
                {{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
                {{- else -}}
                {{- $name := default .Chart.Name .Values.nameOverride -}}
                {{- $releaseName := regexReplaceAll "(-?[^a-z\\d\\-])+-?" (lower .Release.Name) "-" -}}
                {{- if contains $name $releaseName -}}
                {{- $releaseName | trunc 63 | trimSuffix "-" -}}
                {{- else -}}
                {{- printf "%s-%s" $releaseName $name | trunc 63 | trimSuffix "-" -}}
                {{- end -}}
                {{- end -}}
                {{- end -}}
            "#},
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: {{ include "law.fullname" . }}
                spec:
                  containers:
                    - name: app
                      image: nginx
                      ports:
                        - containerPort: {{ .Values.port }}
            "#},
        ),
    ])?;

    assert_helm_verdicts(
        &schema,
        &[
            (
                "defaults accepted",
                json!({"nameOverride": "", "fullnameOverride": "", "port": 8080}),
            ),
            (
                "clean nameOverride accepted",
                json!({"nameOverride": "web", "fullnameOverride": "", "port": 80}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "bad containerPort string rejected once regexReplaceAll releaseName certifies plain fullname",
            json!({"nameOverride": "", "fullnameOverride": "", "port": "not-an-int"}),
        )],
        false,
    )
}

#[test]
fn tc5_1_regex_replace_constant_folds_app_version_and_sanitizes_quoted_input() -> eyre::Result<()> {
    let chart = indoc! {"
        apiVersion: v2
        name: law
        version: 0.1.0
        appVersion: 16.4.0-rc1+
    "};
    let schema = provider_law_schema(&[
        ("Chart.yaml", chart),
        (
            "values.yaml",
            indoc! {r"
                tag: v1
                port: 80
            "},
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: demo
                  labels:
                    app.kubernetes.io/version: {{ regexReplaceAll "[^A-Za-z0-9]+$" (trunc 63 .Chart.AppVersion) "" | quote }}
                    tag: "{{ regexReplaceAllLiteral "[^a-z0-9-]" .Values.tag "-" }}"
                spec:
                  containers:
                    - name: app
                      image: nginx
                      ports:
                        - containerPort: {{ .Values.port }}
            "#},
        ),
    ])?;

    assert_helm_verdicts(
        &schema,
        &[
            ("defaults accepted", json!({"tag": "v1", "port": 80})),
            (
                "quotes, backslashes, newlines, template openers, and unicode in tag are sanitized and accepted",
                json!({"tag": "a\"b\\c\n{{ .Values.x }}é", "port": 80}),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &schema,
        &[(
            "bad containerPort rejected even when tag contains quotes",
            json!({"tag": "a\"b", "port": "bad"}),
        )],
        false,
    )
}

#[test]
fn tc5_1_trim_preserves_truncatable_word_plain_scalar_and_constraints() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r"
                port: 80
            "},
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                {{- $releaseName := regexReplaceAll "(-?[^a-z\\d\\-])+-?" (lower .Release.Name) "-" -}}
                apiVersion: v1
                kind: Pod
                metadata:
                  name: {{ printf "%s-%s" $releaseName "app" | trunc 63 | trimSuffix "-" | trim }}
                spec:
                  containers:
                    - name: app
                      image: nginx
                      ports:
                        - containerPort: {{ .Values.port }}
            "#},
        ),
    ])?;

    assert_helm_verdicts(&schema, &[("defaults accepted", json!({"port": 80}))], true)?;
    assert_helm_verdicts(
        &schema,
        &[(
            "bad containerPort rejected when trim preserves truncatable word",
            json!({"port": "bad"}),
        )],
        false,
    )
}

#[test]
fn tc5_1_regex_replace_dollar_capture_expansion_widens_soundly() -> eyre::Result<()> {
    let schema = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {r"
                raw: demo
                port: 80
            "},
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: {{ regexReplaceAll "(.*)" .Values.raw "$1" }}
                spec:
                  containers:
                    - name: app
                      image: nginx
                      ports:
                        - containerPort: {{ .Values.port }}
            "#},
        ),
    ])?;

    // Helm 4.2.3 expands `$1` verbatim, allowing `.Values.raw` to split into a valid Pod plus a
    // ConfigMap whose quoted string absorbs the trailing `containerPort: not-an-int"`.
    assert_helm_verdicts(
        &schema,
        &[
            ("defaults accepted", json!({"raw": "demo", "port": 80})),
            (
                "capture expansion injecting multi-document boundary absorbs non-int port and is accepted",
                json!({
                    "raw": "demo\nspec:\n  containers:\n    - name: ok\n      image: nginx\n---\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: tail\ndata:\n  ignored: \"",
                    "port": "not-an-int\"",
                }),
            ),
        ],
        true,
    )
}

/// Real Helm 4.2.3 receipts (`transfer/helm-receipts/tc5-1/re2-repeat-receipts.txt`): Go's
/// `regexp/syntax` treats `{01}`, `{1, 3}`, and `{,3}` as literal braces (not quantifiers), and
/// rejects `{3,1}` and `{1001}` at compile time. Using the single Go RE2 parser prevents false
/// rejections on valid Pods where `regexReplaceAll` leaves the subject non-empty, and abstains on
/// invalid counts.
#[test]
fn tc5_1_go_re2_noncanonical_and_invalid_repeats_match_helm_semantics() -> eyre::Result<()> {
    let noncanonical = provider_law_schema(&[
        ("Chart.yaml", CHART),
        (
            "values.yaml",
            indoc! {"
                port: 80
            "},
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                {{- if not (regexReplaceAll "(?s).{01}" "foo" "") }}
                {{- fail "(?s).{01} must keep foo" }}
                {{- end }}
                {{- if not (regexReplaceAll "a{01}" "a" "") }}
                {{- fail "a{01} must keep a" }}
                {{- end }}
                {{- if not (regexReplaceAll "a{1, 3}" "aa" "") }}
                {{- fail "a{1, 3} must keep aa" }}
                {{- end }}
                {{- if not (regexReplaceAll "a{,3}" "aa" "") }}
                {{- fail "a{,3} must keep aa" }}
                {{- end }}
                {{- if regexReplaceAll "a{01}" "a{01}" "" }}
                {{- fail "a{01} must strip literal a{01}" }}
                {{- end }}
                apiVersion: v1
                kind: Pod
                metadata:
                  name: {{ regexReplaceAll "a{01}" "a" "" }}
                spec:
                  containers:
                    - name: app
                      image: nginx
                      ports:
                        - containerPort: {{ .Values.port }}
            "#},
        ),
    ])?;

    assert_helm_verdicts(
        &noncanonical,
        &[(
            "valid Pod renders when non-canonical Go RE2 repeats stay literal",
            json!({"port": 80}),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &noncanonical,
        &[(
            "invalid containerPort still rejected after literal repeat evaluation",
            json!({"port": "bad"}),
        )],
        false,
    )?;

    // Invalid Go RE2 repeat counts (`{3,1}` and `{1001}`) abstain cleanly and never reject
    // guarded charts whose inactive branch does not execute the invalid regex.
    for invalid_pattern in ["a{3,1}", "a{1001}"] {
        let template = formatdoc! {r#"
            {{{{- if .Values.run }}}}
            {{{{- $_ := regexReplaceAll "{invalid_pattern}" "aaa" "" }}}}
            {{{{- end }}}}
            apiVersion: v1
            kind: Pod
            metadata:
              name: demo
            spec:
              containers:
                - name: app
                  image: nginx
        "#};
        let schema = provider_law_schema(&[
            ("Chart.yaml", CHART),
            ("values.yaml", "run: false\n"),
            ("templates/pod.yaml", &template),
        ])?;
        assert_helm_verdicts(
            &schema,
            &[(
                "guarded invalid repeat count renders when branch is inactive",
                json!({"run": false}),
            )],
            true,
        )?;
    }
    Ok(())
}

#[test]
fn regex_replacement_folds_sanitized_chart_metadata() -> eyre::Result<()> {
    let chart = indoc! {r#"
        apiVersion: v2
        name: law
        version: 0.1.0
        appVersion: "a\u200b"
    "#};
    for function in [
        "regexReplaceAll",
        "regexReplaceAllLiteral",
        "mustRegexReplaceAll",
        "mustRegexReplaceAllLiteral",
    ] {
        let template = formatdoc! {r#"
            {{{{- if .Values.run }}}}
            {{{{- if {function} .Chart.AppVersion "a" "" }}}}
            {{{{- fail "bad" }}}}
            {{{{- end }}}}
            {{{{- end }}}}
            {CONFIG_MAP}
        "#};
        let schema = law_schema(&[
            ("Chart.yaml", chart),
            ("values.yaml", "run: true\n"),
            ("templates/config.yaml", &template),
        ])?;
        assert_helm_verdicts(&schema, &[(function, json!({"run": true}))], true)?;
    }
    Ok(())
}

/// Real Helm 4.2.3 receipts `repro_inner_break_ok`, `repro_outer_empty_rejects_int_s`,
/// `symbolic_empty_inner_break`, and `symbolic_nil_inner_break`: `break` in an inner empty
/// `range`'s `else` exits only the inner `range`, keeping `$ok = true` so `.Values.s` is not
/// constrained when `.Values.m` is non-empty.
#[test]
fn nested_empty_range_else_break_accepts_helm_valid_doc() -> eyre::Result<()> {
    let literal_break = template_law_schema(
        indoc! {r#"
            m:
              - 1
            s: "ok"
        "#},
        &[
            indoc! {r"
                {{- $ok := false -}}
                {{- range .Values.m -}}
                  {{- range list -}}{{- else -}}{{- break -}}{{- end -}}
                  {{- $ok = true -}}
                {{- end -}}
                {{- if not $ok -}}{{- upper .Values.s -}}{{- end -}}
            "},
            CONFIG_MAP,
            indoc! {"
                data:
                  ok: {{ $ok | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &literal_break,
        &[(
            "repro_inner_break_ok: inner empty else break keeps $ok=true so upper .Values.s never runs",
            json!({ "m": [1], "s": 7 }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &literal_break,
        &[(
            "repro_outer_empty_rejects_int_s: empty outer leaves $ok=false so upper 7 aborts",
            json!({ "m": [], "s": 7 }),
        )],
        false,
    )?;

    let symbolic_break = template_law_schema(
        indoc! {r#"
            m:
              - 1
            inner: []
            s: "ok"
        "#},
        &[
            indoc! {r"
                {{- $ok := false -}}
                {{- range .Values.m -}}
                  {{- range $.Values.inner -}}{{- else -}}{{- break -}}{{- end -}}
                  {{- $ok = true -}}
                {{- end -}}
                {{- if not $ok -}}{{- upper .Values.s -}}{{- end -}}
            "},
            CONFIG_MAP,
            indoc! {"
                data:
                  ok: {{ $ok | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &symbolic_break,
        &[
            (
                "symbolic_empty_inner_break: empty inner else break still sets $ok=true",
                json!({ "m": [1], "inner": [], "s": 7 }),
            ),
            (
                "symbolic_nil_inner_break: nil inner else break still sets $ok=true",
                json!({ "m": [1], "inner": null, "s": 7 }),
            ),
            (
                "symbolic non-empty inner sets $ok=true",
                json!({ "m": [1], "inner": [9], "s": 7 }),
            ),
        ],
        true,
    )?;
    assert_helm_verdicts(
        &symbolic_break,
        &[(
            "empty outer leaves $ok=false so upper 7 aborts",
            json!({ "m": [], "inner": [], "s": 7 }),
        )],
        false,
    )
}

/// Real Helm 4.2.3 receipts `symbolic_else_continue_keeps_ok_false_rejects_int_s` and
/// `symbolic_else_continue_nonempty_sets_ok_true_accepts_int_s`: `continue` in an inner empty
/// `range`'s `else` advances the outer `range`, leaving `$ok = false` and enforcing `upper .Values.s`.
#[test]
fn nested_empty_range_else_continue_keeps_outer_guard() -> eyre::Result<()> {
    let symbolic_continue = template_law_schema(
        indoc! {r#"
            m:
              - 1
            inner: []
            s: "ok"
        "#},
        &[
            indoc! {r"
                {{- $ok := false -}}
                {{- range .Values.m -}}
                  {{- range $.Values.inner -}}{{- else -}}{{- continue -}}{{- end -}}
                  {{- $ok = true -}}
                {{- end -}}
                {{- if not $ok -}}{{- upper .Values.s -}}{{- end -}}
            "},
            CONFIG_MAP,
            indoc! {"
                data:
                  ok: {{ $ok | quote }}
            "},
        ],
        "",
    )?;
    assert_helm_verdicts(
        &symbolic_continue,
        &[(
            "symbolic_else_continue_nonempty_sets_ok_true_accepts_int_s: non-empty inner avoids else continue",
            json!({ "m": [1], "inner": [9], "s": 7 }),
        )],
        true,
    )?;
    assert_helm_verdicts(
        &symbolic_continue,
        &[(
            "symbolic_else_continue_keeps_ok_false_rejects_int_s: empty inner else continue skips $ok=true so upper 7 aborts",
            json!({ "m": [1], "inner": [], "s": 7 }),
        )],
        false,
    )
}
