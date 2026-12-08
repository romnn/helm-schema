//! Helm 4.2.3 laws for analysis validity beside the guard (ADR 0072 §2, §5).
//!
//! Ported from the read-effect lane: its 29 alias, order, bound and capture laws, its 23 circuit
//! laws, its 8 join cases and its frozen-before-call reductions. Each document is the user overlay
//! coalesced over the chart defaults (cross-checked against Helm's coalescer), and each verdict is
//! real `helm template --kube-version 1.29.0`. `transfer/validity-laws/laws.py` regenerates every
//! chart, overlay, coalesced document and Helm receipt.

use color_eyre::eyre;
use serde_json::{Value, json};
use std::fmt::Write as _;

use test_util::prelude::sim_assert_eq;

use super::r3b_laws::template_law_schema;

const CONFIG_MAP: &str = indoc::indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: law
"};

/// The values Helm validates: `overlay` coalesced over `defaults` (no key is nulled here).
fn coalesced(defaults: &Value, overlay: &Value) -> Value {
    match (defaults, overlay) {
        (Value::Object(defaults), Value::Object(overlay)) => {
            let mut merged = defaults.clone();
            for (key, value) in overlay {
                let value = match defaults.get(key) {
                    Some(default) => coalesced(default, value),
                    None => value.clone(),
                };
                merged.insert(key.clone(), value);
            }
            Value::Object(merged)
        }
        (_, overlay) => overlay.clone(),
    }
}

/// Compares the schema's verdict on every case with Helm's: `true` where Helm renders.
fn assert_cases(
    defaults: &Value,
    template: &str,
    cases: &[(&str, Value, bool)],
) -> eyre::Result<()> {
    let schema = template_law_schema(
        &serde_json::to_string(defaults)?,
        &[template, CONFIG_MAP],
        "",
    )?;
    let validator = jsonschema::validator_for(&schema)?;
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

const READER: &str = "{{- $_ := .Values.x.enabled -}}\n";
const REPLACEMENT: &str = r#"{{- $_ := set .Values "x" (dict "enabled" true) -}}"#;

fn reader_defaults() -> Value {
    json!({"run": false, "program": "", "x": {"enabled": false}})
}

fn call(program: &str, data: &str) -> String {
    format!("{{{{- $_ := tpl {program} {data} -}}}}\n")
}

/// `tpl` executes against its data argument (Helm `engine.go` `tpl`): a program run with the
/// root context, or with a dict holding the same `.Values`, writes what the later read sees; one
/// run with a detached or copied context writes nothing the read sees.
fn assert_context_laws(data: &str, writes_values: bool) -> eyre::Result<()> {
    let defaults = reader_defaults();
    let conditional = format!(
        "{{{{- if .Values.run -}}}}{}{{{{- end -}}}}{READER}",
        call(".Values.program", data)
    );
    assert_cases(
        &defaults,
        &conditional,
        &[
            ("inert", json!({"run": true, "x": false}), false),
            (
                "skipped",
                json!({"x": false, "program": REPLACEMENT}),
                false,
            ),
            (
                "replacement",
                json!({"run": true, "x": false, "program": REPLACEMENT}),
                writes_values,
            ),
            ("valid", json!({"run": true, "program": REPLACEMENT}), true),
        ],
    )?;
    let unconditional = format!("{}{READER}", call(".Values.program", data));
    assert_cases(
        &defaults,
        &unconditional,
        &[(
            "unconditional replacement",
            json!({"x": false, "program": REPLACEMENT}),
            writes_values,
        )],
    )
}

#[test]
fn a_root_context_program_reaches_the_later_read() -> eyre::Result<()> {
    assert_context_laws(".", true)
}

#[test]
fn an_aliased_values_program_reaches_the_later_read() -> eyre::Result<()> {
    assert_context_laws(r#"(dict "Values" .Values)"#, true)
}

#[test]
#[ignore = "target: write-free reach scoped to the objects the argument reaches (read-effect footprint); the chain scopes an effect to its instance, so a detached context still taints the read"]
fn a_detached_values_program_leaves_the_later_read() -> eyre::Result<()> {
    assert_context_laws(r#"(dict "Values" (dict))"#, false)
}

#[test]
#[ignore = "target: write-free reach scoped to the objects the argument reaches (read-effect footprint); the chain scopes an effect to its instance, so a deep copy still taints the read"]
fn a_copied_context_program_leaves_the_later_read() -> eyre::Result<()> {
    assert_context_laws("(deepCopy .)", false)
}

/// Template actions run in order: a comparison before the program reads the input, one after it
/// reads the repair; a non-string program aborts at `tpl` itself.
#[test]
fn a_comparison_before_the_program_keeps_its_rejection() -> eyre::Result<()> {
    let defaults = json!({"run": false, "program": "", "x": {"enabled": false}, "mode": "single"});
    let comparison = "{{- $_ := eq .Values.mode \"single\" -}}\n";
    let repair = r#"{{- $_ := set .Values "mode" "single" -}}"#;
    assert_cases(
        &defaults,
        &format!("{comparison}{}", call(".Values.program", ".")),
        &[(
            "comparison before the repair",
            json!({"mode": false, "program": repair}),
            false,
        )],
    )
}

#[test]
fn a_comparison_after_the_program_reads_its_repair() -> eyre::Result<()> {
    let defaults = json!({"run": false, "program": "", "x": {"enabled": false}, "mode": "single"});
    let comparison = "{{- $_ := eq .Values.mode \"single\" -}}\n";
    let repair = r#"{{- $_ := set .Values "mode" "single" -}}"#;
    assert_cases(
        &defaults,
        &format!("{}{comparison}", call(".Values.program", ".")),
        &[
            (
                "repair before the comparison",
                json!({"mode": false, "program": repair}),
                true,
            ),
            (
                "invalid program argument",
                json!({"program": {"unexpected": "map"}}),
                false,
            ),
        ],
    )
}

/// Writes to a fresh local map never reach the receiver, however many there are.
#[test]
#[ignore = "target: write-free reach scoped to the objects the argument reaches (read-effect footprint); the detached program still taints the read"]
fn many_disjoint_writes_keep_the_original_receiver() -> eyre::Result<()> {
    let setters = (0..530).fold(String::new(), |mut setters, index| {
        let _ = write!(
            setters,
            r#"{{{{- $_ := set $unrelated "k{index}" true -}}}}"#
        );
        setters
    });
    let template = format!(
        "{}{{{{- $unrelated := dict -}}}}{setters}{READER}",
        call(".Values.program", r#"(dict "Values" (dict))"#)
    );
    assert_cases(
        &reader_defaults(),
        &template,
        &[
            (
                "many disjoint writes keep the original receiver",
                json!({"x": false, "program": REPLACEMENT}),
                false,
            ),
            ("valid control", json!({"program": REPLACEMENT}), true),
        ],
    )
}

/// 512 identical programs and a last repairing one: skipped, they leave the input; run, the last
/// repairs it. The 512 calls state one atom.
#[test]
fn overlapping_writers_need_the_last_repair() -> eyre::Result<()> {
    let mut defaults = reader_defaults();
    if let Some(fields) = defaults.as_object_mut() {
        fields.insert("repair".to_owned(), json!(""));
    }
    let template = format!(
        "{{{{- if .Values.run -}}}}{}{}{{{{- end -}}}}{READER}",
        call(".Values.program", ".").repeat(512),
        call(".Values.repair", ".")
    );
    assert_cases(
        &defaults,
        &template,
        &[
            (
                "all overlapping writers skipped",
                json!({"x": false, "repair": REPLACEMENT}),
                false,
            ),
            (
                "last overlapping writer repairs",
                json!({"run": true, "x": false, "repair": REPLACEMENT}),
                true,
            ),
        ],
    )
}

/// `include` captures text and Sprig filters the captured strings (Helm `engine.go` `include`).
#[test]
#[ignore = "target: TextCapture of an unresolved sibling (the line accepts it too)"]
fn an_unknown_sibling_capture_keeps_the_tls_failure() -> eyre::Result<()> {
    let template = indoc::indoc! {r#"
        {{- define "law.first" -}}{{ .Values.message }}{{- end -}}
        {{- define "law.second" -}}{{ if .Values.tls }}TLS requires a certificate{{ end }}{{- end -}}
        {{- $messages := list (include "law.first" .) -}}
        {{- $messages = append $messages (include "law.second" .) -}}
        {{- if join "\n" (without $messages "") -}}
        {{- fail "validation failed" -}}
        {{- end -}}
    "#};
    assert_cases(
        &json!({"message": "", "tls": false}),
        template,
        &[
            (
                "unknown sibling keeps the TLS failure",
                json!({"tls": true}),
                false,
            ),
            ("two empty captures", json!({}), true),
        ],
    )
}

const AFFINITY: &str = indoc::indoc! {r#"

    {{- with .Values.affinity }}
    {{- $_ := hasKey . "podAffinity" }}
    {{- end }}
"#};
const AFFINITY_WRITER: &str = r#"{{- $_ := set $.Values "affinity" (dict) -}}"#;
const INERT: &str = "ordinary literal";

/// Optional programs, one per guard: skipped or inert, the later `hasKey` still fails on a
/// non-map affinity; the last one run can repair it.
#[test]
fn optional_programs_keep_the_affinity_failure() -> eyre::Result<()> {
    for count in [1, 8, 16, 32] {
        let body = (0..count)
            .map(|index| {
                format!(
                    "{{{{- if .Values.go{index} -}}}}{{{{- $_ := tpl .Values.p{index} $ -}}}}{{{{- end -}}}}"
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut defaults = serde_json::Map::new();
        defaults.insert("affinity".to_owned(), json!({}));
        let mut all_inert = serde_json::Map::new();
        for index in 0..count {
            defaults.insert(format!("go{index}"), json!(false));
            defaults.insert(format!("p{index}"), json!(""));
            all_inert.insert(format!("go{index}"), json!(true));
            all_inert.insert(format!("p{index}"), json!(INERT));
        }
        all_inert.insert("affinity".to_owned(), json!(true));
        let mut last = serde_json::Map::new();
        last.insert("affinity".to_owned(), json!(true));
        last.insert(format!("go{}", count - 1), json!(true));
        last.insert(format!("p{}", count - 1), json!(AFFINITY_WRITER));
        assert_cases(
            &Value::Object(defaults),
            &format!("{body}{AFFINITY}"),
            &[
                ("all skipped", json!({"affinity": true}), false),
                ("all inert", Value::Object(all_inert), false),
                ("last repairs", Value::Object(last), true),
            ],
        )?;
    }
    Ok(())
}

fn karpenter(data: &str) -> String {
    format!(
        "{{{{- $_ := required \"cluster name\" .Values.clusterName -}}}}{{{{- if .Values.run -}}}}{{{{- $_ := tpl .Values.program {data} -}}}}{{{{- end -}}}}{AFFINITY}"
    )
}

fn karpenter_defaults() -> Value {
    json!({"clusterName": "filled", "affinity": {}, "run": false, "program": ""})
}

#[test]
fn a_root_program_repairs_the_affinity() -> eyre::Result<()> {
    assert_cases(
        &karpenter_defaults(),
        &karpenter("$"),
        &[
            (
                "inert",
                json!({"affinity": true, "run": true, "program": INERT}),
                false,
            ),
            (
                "skipped",
                json!({"affinity": true, "program": AFFINITY_WRITER}),
                false,
            ),
            (
                "writer",
                json!({"affinity": true, "run": true, "program": AFFINITY_WRITER}),
                true,
            ),
        ],
    )
}

#[test]
fn a_copied_context_program_keeps_the_affinity_failure_when_inert() -> eyre::Result<()> {
    assert_cases(
        &karpenter_defaults(),
        &karpenter("(deepCopy $)"),
        &[
            (
                "inert",
                json!({"affinity": true, "run": true, "program": INERT}),
                false,
            ),
            (
                "skipped",
                json!({"affinity": true, "program": AFFINITY_WRITER}),
                false,
            ),
        ],
    )
}

#[test]
#[ignore = "target: write-free reach scoped to the objects the argument reaches (read-effect footprint); a copied context still taints the later read"]
fn a_copied_context_program_cannot_repair_the_affinity() -> eyre::Result<()> {
    assert_cases(
        &karpenter_defaults(),
        &karpenter("(deepCopy $)"),
        &[(
            "writer",
            json!({"affinity": true, "run": true, "program": AFFINITY_WRITER}),
            false,
        )],
    )
}

const OVERWRITE: &str = indoc::indoc! {r#"
    {{- $frozen := .Values.mode -}}
    {{- $_ := tpl .Values.program $ -}}
    {{- if .Values.overwrite -}}
    {{- $_ := set .Values "x" (dict "enabled" true) -}}
    {{- end -}}
    {{- $_ := .Values.x.enabled -}}
    {{- $_ := .Values.sibling.enabled -}}
    {{- $_ := eq $frozen "allowed" -}}
"#};
const MODE_WRITER: &str = r#"{{- $_ := set $.Values "mode" "allowed" -}}"#;

fn frozen_defaults() -> Value {
    json!({
        "program": "",
        "mode": "allowed",
        "overwrite": false,
        "x": {"enabled": true},
        "sibling": {"enabled": true},
    })
}

/// A template write after the program replaces only its member; every other read still sees
/// the input under an inert program.
#[test]
fn an_overwritten_member_renders_and_original_members_reject() -> eyre::Result<()> {
    assert_cases(
        &frozen_defaults(),
        OVERWRITE,
        &[
            (
                "selected member overwritten",
                json!({"overwrite": true, "x": false}),
                true,
            ),
            ("unselected member original", json!({"x": false}), false),
            (
                "inert program original",
                json!({"overwrite": false, "x": false, "program": INERT}),
                false,
            ),
            (
                "sibling still original",
                json!({"overwrite": true, "sibling": false}),
                false,
            ),
        ],
    )
}

/// A scalar bound before the program keeps the value it read: the program's later write cannot
/// repair it. The chain claims facts after an atom only under it, so these stay open until the
/// frozen operand rule scopes the comparison to the read before the call.
#[test]
#[ignore = "target: S1 frozen operand rule (a scalar bound before the call is over-tainted by the later atom; sound, see transfer/design-validity-chain.md Risks)"]
fn a_scalar_read_before_the_program_keeps_its_rejection() -> eyre::Result<()> {
    let witness = json!({"mode": false, "overwrite": true, "program": MODE_WRITER});
    let base = "{{- $frozen := .Values.mode -}}{{- $_ := tpl .Values.program $ -}}";
    let check = "{{- $_ := eq $frozen \"allowed\" -}}\n";
    let overwrite = r#"{{- if .Values.overwrite -}}{{- $_ := set .Values "x" (dict "enabled" true) -}}{{- end -}}"#;
    let read = "{{- $_ := .Values.x.enabled -}}{{- $_ := .Values.sibling.enabled -}}";
    for body in [
        String::new(),
        read.to_owned(),
        "{{- if .Values.overwrite -}}{{- end -}}".to_owned(),
        overwrite.to_owned(),
        format!("{overwrite}{read}"),
        r#"{{- if eq (sha256sum .Values.overwrite) "opaque" -}}{{- end -}}"#.to_owned(),
    ] {
        assert_cases(
            &frozen_defaults(),
            &format!("{base}{body}{check}"),
            &[("frozen before call", witness.clone(), false)],
        )?;
    }
    assert_cases(
        &frozen_defaults(),
        OVERWRITE,
        &[("frozen before call", witness, false)],
    )
}

fn join_defaults() -> Value {
    json!({"mode": "allowed", "program": "", "switch": false})
}

const JOIN_CALL: &str = "{{- $_ := tpl .Values.program $ -}}";

/// A join after the program keeps the values each arm selected; the inert program changes
/// nothing, and a writer can change which arm runs.
#[test]
fn joins_keep_the_selected_values_beside_validity() -> eyre::Result<()> {
    let switch_writer = r#"{{- $_ := set $.Values "switch" false -}}"#;
    for template in [
        format!(
            "{{{{- $joined := \"allowed\" -}}}}{JOIN_CALL}{{{{- if .Values.switch -}}}}{{{{- $joined = true -}}}}{{{{- else -}}}}{{{{- $joined = \"allowed\" -}}}}{{{{- end -}}}}{{{{- $_ := eq $joined \"allowed\" -}}}}\n"
        ),
        format!(
            "{{{{- $local := dict \"value\" \"allowed\" -}}}}{JOIN_CALL}{{{{- if .Values.switch -}}}}{{{{- $_ := set $local \"value\" true -}}}}{{{{- else -}}}}{{{{- $_ := set $local \"value\" \"allowed\" -}}}}{{{{- end -}}}}{{{{- $_ := eq $local.value \"allowed\" -}}}}\n"
        ),
    ] {
        assert_cases(
            &join_defaults(),
            &template,
            &[
                (
                    "inert program keeps the rejecting arm",
                    json!({"switch": true}),
                    false,
                ),
                (
                    "inert program keeps the accepting arm",
                    json!({"switch": false}),
                    true,
                ),
                (
                    "a writer can change the selected arm",
                    json!({"switch": true, "program": switch_writer}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn a_join_after_the_program_accepts_a_valid_earlier_operand() -> eyre::Result<()> {
    let template = format!(
        "{{{{- $frozen := .Values.mode -}}}}{JOIN_CALL}{{{{- if .Values.switch -}}}}{{{{- end -}}}}{{{{- $_ := eq $frozen \"allowed\" -}}}}\n"
    );
    assert_cases(
        &join_defaults(),
        &template,
        &[(
            "valid earlier operand renders",
            json!({"program": MODE_WRITER}),
            true,
        )],
    )
}

#[test]
#[ignore = "target: S1 frozen operand rule (a scalar bound before the call is over-tainted by the later atom)"]
fn a_join_after_the_program_keeps_an_earlier_operand_rejection() -> eyre::Result<()> {
    let template = format!(
        "{{{{- $frozen := .Values.mode -}}}}{JOIN_CALL}{{{{- if .Values.switch -}}}}{{{{- end -}}}}{{{{- $_ := eq $frozen \"allowed\" -}}}}\n"
    );
    assert_cases(
        &join_defaults(),
        &template,
        &[(
            "earlier operand still rejects",
            json!({"mode": false, "switch": true, "program": MODE_WRITER}),
            false,
        )],
    )
}

/// Counts every `helm_schema_ir::counters` span by name.
struct Counters(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<&'static str, usize>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Counters {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = attributes.metadata();
        if metadata.target() == "helm_schema_ir::counters"
            && let Ok(mut counts) = self.0.lock()
        {
            *counts.entry(metadata.name()).or_default() += 1;
        }
    }
}

fn counters_of(template: &str) -> eyre::Result<std::collections::BTreeMap<&'static str, usize>> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let counts = std::sync::Arc::default();
    let subscriber = tracing_subscriber::registry().with(Counters(std::sync::Arc::clone(&counts)));
    let defaults = json!({
        "a": false, "b": false, "c": false, "name": "n", "v": "v",
        "p1": "", "p2": "", "p3": "", "x": {"enabled": true},
    });
    tracing::subscriber::with_default(subscriber, || {
        template_law_schema(
            &serde_json::to_string(&defaults)?,
            &[template, CONFIG_MAP],
            "",
        )
    })?;
    let counts = counts
        .lock()
        .map_err(|_| eyre::eyre!("a counting layer never panics"))?
        .clone();
    Ok(counts)
}

/// The chain's performance law (transfer/design-validity-chain.md): unknown programs add no
/// runtime-guard node, compatibility query or value-choice lift over the same template with each
/// `tpl` replaced by an action-free literal, and the chain holds at most one node per call plus
/// one per join whose arms' heads differ.
#[test]
fn opaque_programs_cost_no_guard_work_over_their_literal_twin() -> eyre::Result<()> {
    let template = |call: &dyn Fn(&str) -> String| {
        format!(
            indoc::indoc! {"
                {{{{- if .Values.a }}}}{{{{ $_ := {} }}}}{{{{ end }}}}
                {{{{- if .Values.b }}}}{{{{ $_ := {} }}}}{{{{ else }}}}{{{{ $_ := {} }}}}{{{{ end }}}}
                {{{{- $_ := upper .Values.name }}}}
                {{{{- if .Values.c }}}}{{{{ $_ := .Values.x.enabled }}}}{{{{ end }}}}
                data:
                  v: {{{{ .Values.v | quote }}}}
            "},
            call("p1"),
            call("p2"),
            call("p3"),
        )
    };
    // Both templates first fail on a non-string program, so `tpl`'s own argument check decides
    // nothing new; only the opaque template runs the programs, the twin formats them.
    let strings = (1..=3).fold(String::new(), |mut strings, index| {
        let _ = writeln!(
            strings,
            "{{{{- if not (kindIs \"string\" .Values.p{index}) }}}}{{{{ fail \"p{index}\" }}}}{{{{ end }}}}"
        );
        strings
    });
    let opaque = counters_of(&format!(
        "{strings}{CONFIG_MAP}{}",
        template(&|program| format!("tpl .Values.{program} $"))
    ))?;
    // The twin calls a function on the same operand, so both record the same invocations.
    let literal = counters_of(&format!(
        "{strings}{CONFIG_MAP}{}",
        template(&|program| format!("printf \"%s\" .Values.{program}"))
    ))?;
    let guard_work = |counts: &std::collections::BTreeMap<&'static str, usize>| {
        [
            "runtime_guard_node",
            "runtime_guard_compatibility",
            "lift_value_choice",
        ]
        .map(|name| (name, counts.get(name).copied().unwrap_or_default()))
    };
    sim_assert_eq!(have: guard_work(&opaque), want: guard_work(&literal));
    // Three calls, and one join (`if .Values.b`) whose arms stated different atoms.
    let nodes = opaque.get("validity_node").copied().unwrap_or_default();
    assert!(
        nodes <= 3 + 1,
        "{nodes} validity nodes for 3 calls and 1 differing join"
    );
    sim_assert_eq!(have: literal.get("validity_node").copied(), want: None);
    Ok(())
}

/// Validates a multi-file chart against Helm 4.2.3 verdicts on coalesced overlays.
fn assert_chart_cases(
    defaults: &Value,
    templates: &[(&str, &str)],
    cases: &[(&str, Value, bool)],
) -> eyre::Result<()> {
    let values = serde_json::to_string(defaults)?;
    let mut files = vec![
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
            "},
        ),
        ("values.yaml", values.as_str()),
    ];
    files.extend_from_slice(templates);
    let schema = super::r3b_laws::law_schema(&files)?;
    let validator = jsonschema::validator_for(&schema)?;
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A chart-authored default `tpl` program that writes a map repairs a later field read on the
/// default arm, while an overridden inert program still rejects.
#[test]
fn default_program_write_repairs_input_on_then_arm() -> eyre::Result<()> {
    let defaults = json!({
        "program": REPLACEMENT,
        "x": {"enabled": false},
    });
    let template = format!("{}{READER}", call(".Values.program", "."));
    assert_cases(
        &defaults,
        &template,
        &[
            ("default_valid", json!({}), true),
            ("default_repaired", json!({"x": false}), true),
            (
                "overridden_inert_fails",
                json!({"program": "plain", "x": false}),
                false,
            ),
            (
                "overridden_action_repaired",
                json!({"program": format!("{REPLACEMENT}\n"), "x": false}),
                true,
            ),
        ],
    )
}

/// A chart-authored default `tpl` program that conditionally overwrites a map with a scalar
/// causes the later field read to reject on default-shaped documents.
#[test]
fn default_program_write_breaks_input_on_then_arm() -> eyre::Result<()> {
    let defaults = json!({
        "program": r#"{{- if .Values.break -}}{{- $_ := set .Values "x" false -}}{{- end -}}"#,
        "break": false,
        "x": {"enabled": true},
    });
    let template = format!("{}{READER}", call(".Values.program", "."));
    assert_cases(
        &defaults,
        &template,
        &[
            ("default_safe", json!({}), true),
            ("default_breaks", json!({"break": true}), false),
            (
                "overridden_inert_safe",
                json!({"program": "plain", "break": true}),
                true,
            ),
            (
                "overridden_inert_bad_x",
                json!({"program": "plain", "x": false}),
                false,
            ),
            (
                "overridden_action_repairs",
                json!({"program": REPLACEMENT, "x": false}),
                true,
            ),
        ],
    )
}

/// A chart-authored default `tpl` program that calls `required` on a missing value rejects
/// default-shaped documents while keeping overridden programs open.
#[test]
fn default_program_required_abort_rejects_default_documents() -> eyre::Result<()> {
    let defaults = json!({
        "loki": {
            "config": indoc::indoc! {r#"
                {{- $bucket := required "Please define loki.storage.bucketNames.chunks" (dig "storage" "bucketNames" "chunks" "" .Values.loki) -}}
                bucket: {{ $bucket }}
            "#},
            "storage": {"bucketNames": {"chunks": ""}},
        }
    });
    let template = indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          config.yaml: |
            {{- tpl .Values.loki.config . | nindent 4 }}
    "};
    assert_chart_cases(
        &defaults,
        &[("templates/cm.yaml", template)],
        &[
            ("default_missing_chunks", json!({}), false),
            (
                "default_with_chunks",
                json!({"loki": {"storage": {"bucketNames": {"chunks": "my-chunks"}}}}),
                true,
            ),
            (
                "overridden_inert_missing_chunks",
                json!({"loki": {"config": "bucket: static"}}),
                true,
            ),
            (
                "overridden_action_missing_chunks",
                json!({"loki": {"config": "{{ .Release.Name }}"}}),
                true,
            ),
            (
                "non_string_program",
                json!({"loki": {"config": 123}}),
                false,
            ),
        ],
    )
}

/// An overridden action-ful `tpl` program still takes the else arm and keeps its validity atom.
#[test]
fn overridden_program_keeps_validity_atom_on_else_arm() -> eyre::Result<()> {
    let defaults = json!({
        "program": "{{- .Values.tag -}}",
        "tag": "v1",
        "x": {"enabled": false},
    });
    let template = format!("{}{READER}", call(".Values.program", "."));
    assert_cases(
        &defaults,
        &template,
        &[
            ("default_valid", json!({}), true),
            ("default_bad_x", json!({"x": false}), false),
            (
                "overridden_inert_bad_x",
                json!({"program": "plain", "x": false}),
                false,
            ),
            (
                "overridden_repairing_action",
                json!({"program": REPLACEMENT, "x": false}),
                true,
            ),
            (
                "overridden_repairing_valid",
                json!({"program": REPLACEMENT}),
                true,
            ),
        ],
    )
}

/// Tempo's shape: a read-only chart-authored default `tpl` program leaves a following `range`
/// able to reject scalar collections on default-shaped documents.
#[test]
fn tempo_readonly_default_program_then_range_over_scalar_rejects() -> eyre::Result<()> {
    let defaults = json!({
        "config": indoc::indoc! {"
            server:
              port: {{ .Values.tempo.port }}
        "},
        "tempo": {
            "port": 3200,
            "extraArgs": {},
        },
    });
    let template = indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
          annotations:
            checksum/config: {{ tpl .Values.config . | sha256sum }}
        data:
          args: |
            {{- range $k, $v := .Values.tempo.extraArgs }}
            - -{{ $k }}={{ $v }}
            {{- end }}
    "};
    assert_chart_cases(
        &defaults,
        &[("templates/cm.yaml", template)],
        &[
            ("default_valid", json!({}), true),
            (
                "default_scalar_string_extra_args",
                json!({"tempo": {"extraArgs": "bad"}}),
                false,
            ),
            (
                "default_scalar_bool_extra_args",
                json!({"tempo": {"extraArgs": true}}),
                false,
            ),
            (
                "default_scalar_int_extra_args",
                json!({"tempo": {"extraArgs": 1}}),
                false,
            ),
            (
                "overridden_inert_scalar_extra_args",
                json!({"config": "server: {}", "tempo": {"extraArgs": "bad"}}),
                false,
            ),
            (
                "overridden_repairing_action",
                json!({
                    "config": r#"{{- $_ := set .Values.tempo "extraArgs" (dict) -}}"#,
                    "tempo": {"extraArgs": "bad"},
                }),
                true,
            ),
        ],
    )
}

/// Repeated calls to a read-only chart-authored default `tpl` program across files and distinct
/// guards preserve exact per-call verdicts and hit the memoization cache.
#[test]
fn repeated_readonly_default_program_memoizes_across_files_and_guards() -> eyre::Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let defaults = json!({
        "a": false,
        "b": false,
        "config": indoc::indoc! {r#"
            {{- $req := required "need x" .Values.x -}}
            val: {{ $req }}
        "#},
        "x": "",
    });
    let file_a = indoc::indoc! {"
        {{- if .Values.a }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law-a
        data:
          c: {{ tpl .Values.config . | sha256sum }}
        {{- end }}
    "};
    let file_b = indoc::indoc! {"
        {{- if .Values.b }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law-b
        data:
          c: {{ tpl .Values.config . | sha256sum }}
        {{- end }}
    "};
    let values = serde_json::to_string(&defaults)?;
    let files = [
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
            "},
        ),
        ("values.yaml", values.as_str()),
        ("templates/a.yaml", file_a),
        ("templates/b.yaml", file_b),
        ("templates/base.yaml", CONFIG_MAP),
    ];
    let counts = std::sync::Arc::default();
    let subscriber = tracing_subscriber::registry().with(Counters(std::sync::Arc::clone(&counts)));
    let schema =
        tracing::subscriber::with_default(subscriber, || super::r3b_laws::law_schema(&files))?;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("neither_enabled", json!({}), true),
        ("a_enabled_missing_x", json!({"a": true}), false),
        ("b_enabled_missing_x", json!({"b": true}), false),
        ("b_enabled_with_x", json!({"b": true, "x": "ok"}), true),
        (
            "b_enabled_overridden",
            json!({"b": true, "config": "static"}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    let counts = counts
        .lock()
        .map_err(|_| eyre::eyre!("a counting layer never panics"))?;
    let hits = counts
        .get("default_tpl_memo_hit")
        .copied()
        .unwrap_or_default();
    assert!(
        hits >= 1,
        "expected at least one memo hit across repeated calls, got {counts:?}"
    );
    Ok(())
}

/// A default `tpl` program that reads `.Template.Name` must not reuse a cached summary from
/// another file.
#[test]
fn default_program_reading_template_name_is_not_stale_across_files() -> eyre::Result<()> {
    let defaults = json!({
        "config": r#"{{- if contains "b.yaml" .Template.Name -}}{{- $r := required "need x" .Values.x -}}{{- end -}}"#,
        "x": "",
    });
    let file_a = format!("{}{CONFIG_MAP}", call(".Values.config", "."));
    let file_b = format!(
        "{}{}",
        call(".Values.config", "."),
        CONFIG_MAP.replace("name: law", "name: law-b")
    );
    assert_chart_cases(
        &defaults,
        &[
            ("templates/a.yaml", file_a.as_str()),
            ("templates/b.yaml", file_b.as_str()),
        ],
        &[
            ("default_missing_x_fails_in_b", json!({}), false),
            ("default_with_x", json!({"x": "ok"}), true),
            ("overridden_inert", json!({"config": "plain"}), true),
        ],
    )
}

/// A partial survival link from an earlier branch (whose failing arm already aborted) must not
/// mask an exact-branch abort that follows after reconvergence.
#[test]
fn abort_after_partial_survival_still_rejects_default_documents() -> eyre::Result<()> {
    let defaults = json!({
        "first": false,
        "probe": "ok",
        "x": "",
        "config": indoc::indoc! {r#"
            {{- if .Values.first }}
            {{- if not (contains "bad" (toJson .Values.probe)) }}ok{{- else }}{{- fail "bad" }}{{- end }}
            {{- else }}
            auth_enabled: true
            {{- end }}
            {{- $b := required "need x" .Values.x }}
            bucket: {{ $b }}
        "#},
    });
    let tpl = format!("{}{CONFIG_MAP}", call(".Values.config", "."));
    assert_chart_cases(
        &defaults,
        &[("templates/cm.yaml", tpl.as_str())],
        &[
            ("default_missing_x_aborts", json!({}), false),
            ("first_true_missing_x_aborts", json!({"first": true}), false),
            ("default_with_x_valid", json!({"x": "chunks"}), true),
            (
                "first_true_with_x_valid",
                json!({"first": true, "x": "chunks"}),
                true,
            ),
            (
                "overridden_inert_program_valid",
                json!({"config": "plain: true\n"}),
                true,
            ),
        ],
    )
}

/// An opaque ranged `tpl` on an untaken sibling branch must not erase the sufficient reach proof
/// of an abort behind the clean arm after reconvergence.
#[test]
fn abort_behind_partial_branch_keeps_certified_sufficient_reach() -> eyre::Result<()> {
    let defaults = json!({
        "gate": false,
        "items": [{"prog": "plain"}],
        "x": "",
    });
    let tpl = format!(
        "{}{CONFIG_MAP}",
        indoc::indoc! {r#"
            {{- if .Values.gate }}
            {{- range .Values.items }}
            {{- $_ := tpl .prog $ }}
            {{- end }}
            {{- end }}
            {{- if .Values.gate }}
            {{- else }}
            {{- $_ := required "need x" .Values.x }}
            {{- end }}
        "#}
    );
    assert_chart_cases(
        &defaults,
        &[("templates/cm.yaml", tpl.as_str())],
        &[
            ("default_gate_false_missing_x_aborts", json!({}), false),
            ("default_gate_false_with_x_valid", json!({"x": "ok"}), true),
            (
                "gate_true_inert_missing_x_valid",
                json!({"gate": true}),
                true,
            ),
            (
                "gate_true_empty_items_missing_x_valid",
                json!({"gate": true, "items": []}),
                true,
            ),
        ],
    )
}

fn sibling_opaque_tpl_schema(defaults: &Value) -> eyre::Result<Value> {
    let values = serde_json::to_string(defaults)?;
    let root_chart = indoc::indoc! {"
        apiVersion: v2
        name: law
        version: 0.1.0
        dependencies:
          - name: alpha
            version: 0.1.0
            condition: alpha.enabled
          - name: beta
            version: 0.1.0
            condition: beta.enabled
    "};
    let alpha_chart = indoc::indoc! {"
        apiVersion: v2
        name: alpha
        version: 0.1.0
    "};
    let beta_chart = indoc::indoc! {"
        apiVersion: v2
        name: beta
        version: 0.1.0
    "};
    // Helm renders `beta` before `alpha`, and both before `root` (descending slash count, then
    // reverse lexical order).
    let beta_tpl = indoc::indoc! {r"
        {{- if .Values.global.prog }}{{- $_ := tpl .Values.global.prog $ }}{{- end }}
        {{- $_ := tpl .Values.prog $ }}
        {{- $_ := .Values.x.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: beta
    "};
    let alpha_tpl = indoc::indoc! {r"
        {{- $_ := .Values.cfg.enabled }}
        {{- $_ := .Values.global.flag.enabled }}
        {{- if .Values.items }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: alpha
    "};
    let root_tpl = indoc::indoc! {r"
        {{- $_ := .Values.migrate.enabled }}
        {{- if .Values.uwsgi }}
        {{- range $k, $v := .Values.uwsgi }}
        {{- $_ := upper $k }}
        {{- end }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: root
    "};
    super::r3b_laws::law_schema(&[
        ("Chart.yaml", root_chart),
        ("values.yaml", values.as_str()),
        ("templates/root.yaml", root_tpl),
        ("charts/alpha/Chart.yaml", alpha_chart),
        (
            "charts/alpha/values.yaml",
            indoc::indoc! {"
                cfg:
                  enabled: true
                items:
                  k: v
            "},
        ),
        ("charts/alpha/templates/alpha.yaml", alpha_tpl),
        ("charts/beta/Chart.yaml", beta_chart),
        (
            "charts/beta/values.yaml",
            indoc::indoc! {r#"
                prog: ""
                x:
                  enabled: true
            "#},
        ),
        ("charts/beta/templates/beta.yaml", beta_tpl),
    ])
}

/// A sibling subchart's opaque `tpl` (including one reading `.Values.global.*`) must not condition
/// another chart instance's facts (member hosts, known failures, or `.Values.global` reads), while
/// still conditioning its own instance's subsequent reads (Helm 4.2.3 `engine.go`).
#[test]
fn sibling_subchart_opaque_tpl_does_not_condition_other_instances() -> eyre::Result<()> {
    let defaults = json!({
        "global": {"prog": "", "flag": {"enabled": true}},
        "migrate": {"enabled": true},
        "uwsgi": {"listen": 1024},
        "alpha": {
            "enabled": true,
            "cfg": {"enabled": true},
            "items": {"k": "v"},
        },
        "beta": {
            "enabled": true,
            "prog": "",
            "x": {"enabled": true},
        },
    });
    let schema = sibling_opaque_tpl_schema(&defaults)?;
    let validator = jsonschema::validator_for(&schema)?;
    let action = r#"{{- $_ := set .Values "x" (dict "enabled" true) -}}"#;
    let cases = [
        ("defaults", json!({}), true),
        (
            "beta_repairs_own_x",
            json!({"beta": {"prog": action, "x": false}}),
            true,
        ),
        (
            "beta_action_cannot_mask_alpha_member_host",
            json!({
                "global": {"prog": "{{ .Release.Name }}"},
                "beta": {"prog": action},
                "alpha": {"cfg": false},
            }),
            false,
        ),
        (
            "beta_action_cannot_mask_alpha_global_read",
            json!({
                "global": {"prog": "{{ .Release.Name }}", "flag": false},
                "beta": {"prog": action},
            }),
            false,
        ),
        (
            "beta_action_cannot_mask_alpha_known_failure",
            json!({
                "global": {"prog": "{{ .Release.Name }}"},
                "beta": {"prog": action},
                "alpha": {"items": [{}]},
            }),
            false,
        ),
        (
            "beta_action_cannot_mask_root_member_host",
            json!({
                "global": {"prog": "{{ .Release.Name }}"},
                "beta": {"prog": action},
                "migrate": false,
            }),
            false,
        ),
        (
            "beta_action_cannot_mask_root_known_failure",
            json!({
                "global": {"prog": "{{ .Release.Name }}"},
                "beta": {"prog": action},
                "uwsgi": [{}],
            }),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A disabled subchart whose opaque `tpl` lies under an unlowerable `*.global.*` guard must still
/// preserve its activation condition (`enabled`) in the lowered necessary reach, so disabling the
/// subchart discharges its validity atom instead of reopening root failures.
#[test]
fn disabled_subchart_opaque_tpl_under_global_guard_preserves_activation_condition()
-> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let sub_tpl = indoc::indoc! {r"
        {{- if and .Values.global.flag (not .Values.useFiles) }}
        {{- $_ := tpl (toYaml .Values.labels) $ }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: sub-cm
    "};
    let root_tpl = indoc::indoc! {r#"
        {{- if eq .Values.db "sub" }}
        {{- $_ := .Values.sub.password }}
        {{- end }}
        {{- range $k, $v := .Values.uwsgi }}
        {{- $_ := upper $k }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: root-cm
    "#};
    let defaults = json!({
        "db": "other",
        "uwsgi": {},
        "sub": {
            "enabled": false,
            "useFiles": false,
            "password": "secret",
            "labels": {},
        },
        "global": {
            "flag": true,
        },
    });
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                db: other
                uwsgi: {}
                sub:
                  enabled: false
                global:
                  flag: true
            "},
        ),
        ("templates/root.yaml", root_tpl),
        ("charts/sub/Chart.yaml", sub_chart),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r"
                useFiles: false
                password: secret
                labels: {}
            "},
        ),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "disabled_subchart_still_rejects_bad_root_uwsgi",
            json!({"uwsgi": [{}]}),
            false,
        ),
        (
            "enabled_subchart_with_inert_labels_still_rejects_bad_root_uwsgi",
            json!({"sub": {"enabled": true}, "uwsgi": [{}]}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Conditional opaque `tpl` whose program has no statable `action_free` predicate records
/// `¬reach` instead of havocking the heap, while keeping reached repairing templates accepted
/// (verified against Helm 4.2.3).
#[test]
fn conditional_unstatable_tpl_preserves_downstream_facts_when_unreached() -> eyre::Result<()> {
    let defaults = json!({"extra": false, "parts": [], "items": {}});
    let template = indoc::indoc! {r#"
        {{- if .Values.extra }}
        {{- $_ := tpl (join "" .Values.parts) $ }}
        {{- end }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
    "#};
    assert_cases(
        &defaults,
        template,
        &[
            ("defaults_valid", json!({}), true),
            (
                "unreached_bad_items_rejected",
                json!({"items": [{}]}),
                false,
            ),
            (
                "reached_repair_accepted",
                json!({
                    "extra": true,
                    "parts": [r#"{{- $_ := set .Values "items" (dict) -}}"#],
                    "items": [{}],
                }),
                true,
            ),
        ],
    )
}

/// An earlier template's requirement is not poisoned by a later template's `¬reach` validity
/// atom (Helm 4.2.3 executes `z.yaml` before `a.yaml` in reverse lexical order).
#[test]
fn earlier_file_requirement_is_not_poisoned_by_later_unreached_tpl() -> eyre::Result<()> {
    let defaults = json!({"extra": false, "parts": [], "items": {}});
    let chart_yaml = indoc::indoc! {r"
        apiVersion: v2
        name: law
        version: 0.1.0
    "};
    let values_yaml = serde_json::to_string(&defaults)?;
    // Executes first in Helm's reverse lexical file order, before `a.yaml`'s `tpl`.
    let earlier = indoc::indoc! {r"
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: z
    "};
    // Executes second, introducing a conditional opaque `tpl` before reading `.Values.items`.
    let later = indoc::indoc! {r#"
        {{- if .Values.extra }}
        {{- $_ := tpl (join "" .Values.parts) $ }}
        {{- end }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: a
    "#};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", chart_yaml),
        ("values.yaml", &values_yaml),
        ("templates/z.yaml", earlier),
        ("templates/a.yaml", later),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "unreached_bad_items_rejected",
            json!({"items": [{}]}),
            false,
        ),
        (
            "later_repair_still_fails_in_earlier_file",
            json!({
                "extra": true,
                "parts": [r#"{{- $_ := set .Values "items" (dict) -}}"#],
                "items": [{}],
            }),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Chart-authored `{{` defaults wrapped in `toString` or a `typeIs "string" | ternary` helper
/// execute on default values while keeping overriding `{{` programs accepted (Helm 4.2.3).
#[test]
fn default_tpl_program_unwraps_tostring_and_select_while_keeping_override_accepted()
-> eyre::Result<()> {
    let defaults = json!({
        "secretName": "{{ upper .Values.label }}-tls",
        "label": "ok",
    });
    let chart_yaml = indoc::indoc! {r"
        apiVersion: v2
        name: law
        version: 0.1.0
    "};
    let values_yaml = serde_json::to_string(&defaults)?;
    let helpers = indoc::indoc! {r#"
        {{- define "render" -}}
        {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
        {{- if contains "{{" (toJson .value) }}
        {{- tpl $value .context }}
        {{- else }}
        {{- $value }}
        {{- end }}
        {{- end -}}
    "#};
    let cm = indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ tpl (.Values.secretName | toString) $ | quote }}
          annotations:
            rendered: {{ include "render" (dict "value" .Values.secretName "context" $) | quote }}
    "#};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", chart_yaml),
        ("values.yaml", &values_yaml),
        ("templates/_helpers.tpl", helpers),
        ("templates/cm.yaml", cm),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "default_tpl_rejects_bad_label",
            json!({"label": 123}),
            false,
        ),
        (
            "override_action_skips_label",
            json!({"secretName": "{{ .Release.Name }}-tls", "label": 123}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// `tpl (toYaml (concat ...)) $` proves the serialized sequence action-free whenever each
/// operand slice is action-free, while keeping any repairing `{{` element accepted (Helm 4.2.3).
#[test]
fn concat_toyaml_tpl_preserves_downstream_facts_when_parts_are_action_free() -> eyre::Result<()> {
    let defaults = json!({"globalEnv": [], "localEnv": [], "items": {}});
    let template = indoc::indoc! {r"
        {{- with (concat .Values.globalEnv .Values.localEnv) }}
        {{- $_ := tpl (toYaml .) $ }}
        {{- end }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
    "};
    assert_cases(
        &defaults,
        template,
        &[
            ("defaults_valid", json!({}), true),
            (
                "nonempty_inert_concat_rejects_bad_items",
                json!({"globalEnv": [{"name": "A", "value": "1"}], "items": [{}]}),
                false,
            ),
            (
                "nonempty_repairing_concat_accepted",
                json!({
                    "globalEnv": [{"name": "A", "value": r#"{{- $_ := set .Values "items" (dict) -}}"#}],
                    "items": [{}],
                }),
                true,
            ),
        ],
    )
}

/// `tpl (toYaml (append ...)) $` and `tpl (toYaml (without ...)) $` prove the serialized
/// sequence action-free whenever their operand values are action-free, while keeping repairing
/// `{{` controls accepted (Helm 4.2.3).
#[test]
fn sequence_edit_and_without_toyaml_tpl_preserve_downstream_facts_when_action_free()
-> eyre::Result<()> {
    let defaults = json!({"base": [], "extra": "plain", "items": {}});
    let template = indoc::indoc! {r#"
        {{- with (append .Values.base .Values.extra) }}
        {{- $_ := tpl (toYaml .) $ }}
        {{- end }}
        {{- with (without .Values.base "drop") }}
        {{- $_ := tpl (toYaml .) $ }}
        {{- end }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
    "#};
    assert_cases(
        &defaults,
        template,
        &[
            ("defaults_valid", json!({}), true),
            (
                "inert_append_and_without_reject_bad_items",
                json!({"base": ["keep"], "extra": "ok", "items": [{}]}),
                false,
            ),
            (
                "repairing_append_extra_accepted",
                json!({
                    "base": ["keep"],
                    "extra": r#"{{- $_ := set .Values "items" (dict) -}}"#,
                    "items": [{}],
                }),
                true,
            ),
            (
                "repairing_base_element_accepted",
                json!({
                    "base": [r#"{{- $_ := set .Values "items" (dict) -}}"#],
                    "items": [{}],
                }),
                true,
            ),
        ],
    )
}

/// Go reslicing can expose a hidden backing element whose `tpl` action repairs a later read
/// (Helm 4.2.3); the visible prefix alone cannot prove the expanded sequence action-free.
#[test]
fn resliced_sequence_keeps_hidden_backing_actions_reachable() -> eyre::Result<()> {
    let defaults = json!({"end": 1, "flag": "ok"});
    let template = indoc::indoc! {r#"
        {{- $all := list "safe" "{{ $_ := set .Values \"flag\" \"ok\" }}" -}}
        {{- $short := slice $all 0 1 -}}
        {{- $expanded := slice $short 0 (int .Values.end) -}}
        {{- $_ := tpl (toYaml $expanded) $ -}}
        {{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}
    "#};
    assert_cases(
        &defaults,
        template,
        &[
            ("inert_prefix_renders", json!({}), true),
            (
                "hidden_backing_action_repairs_flag",
                json!({"end": 2, "flag": "bad"}),
                true,
            ),
        ],
    )
}

/// Recording `PathLink` and local-binding validity keeps `required` on a pre-bound local variable
/// inside a conditional opaque `tpl` branch rejected (Go locals holding `nil`/`""` are immutable
/// across `tpl`), while still accepting repairs of post-`tpl` `.Values` reads and post-`tpl`
/// branch guards (Helm 4.2.3).
#[test]
fn prebound_local_required_inside_conditional_tpl_branch_stays_rejected() -> eyre::Result<()> {
    let defaults = json!({
        "enabled": false,
        "password": "",
        "pw2": "",
        "after": "ok",
        "flag": false,
        "parts": [],
        "items": {},
    });
    let template = indoc::indoc! {r#"
        {{- if .Values.enabled }}
        {{- $pw := .Values.password }}
        {{- $pw2 := .Values.pw2 }}
        {{- $_ := tpl (join "" .Values.parts) $ }}
        {{- $_ := required "password required" $pw }}
        {{- $_ := required "after required" .Values.after }}
        {{- if .Values.flag }}
        {{- $_ := required "guarded required" $pw2 }}
        {{- end }}
        {{- end }}
        {{- range $k, $v := .Values.items }}
        {{- $_ := upper $k }}
        {{- end }}
    "#};
    assert_cases(
        &defaults,
        template,
        &[
            ("defaults_valid", json!({}), true),
            (
                "unreached_bad_items_rejected",
                json!({"items": [{}]}),
                false,
            ),
            (
                "reached_missing_prebound_password_rejected",
                json!({"enabled": true, "password": "", "parts": ["plain"]}),
                false,
            ),
            (
                "reached_tpl_set_cannot_repair_prebound_scalar",
                json!({
                    "enabled": true,
                    "password": "",
                    "parts": [r#"{{- $_ := set .Values "password" "fixed" -}}"#],
                }),
                false,
            ),
            (
                "reached_tpl_set_can_repair_post_tpl_values_read",
                json!({
                    "enabled": true,
                    "password": "ok",
                    "after": "",
                    "parts": [r#"{{- $_ := set .Values "after" "fixed" -}}"#],
                }),
                true,
            ),
            (
                "reached_tpl_set_can_disable_post_tpl_branch_guard",
                json!({
                    "enabled": true,
                    "password": "ok",
                    "flag": true,
                    "parts": [r#"{{- $_ := set .Values "flag" false -}}"#],
                }),
                true,
            ),
            (
                "reached_valid_password_allows_tpl_repair_of_downstream_items",
                json!({
                    "enabled": true,
                    "password": "ok",
                    "parts": [r#"{{- $_ := set .Values "items" (dict) -}}"#],
                    "items": [{}],
                }),
                true,
            ),
        ],
    )
}

#[test]
fn inspecting_a_member_under_a_guard_only_requires_its_host_when_reached() -> eyre::Result<()> {
    assert_cases(
        &json!({"enabled": false, "probe": {"port": 80}}),
        indoc::indoc! {r#"
            {{- if .Values.enabled }}
            {{- if kindIs "map" .Values.probe }}{{ $_ := .Values.probe.port }}{{ end }}
            {{- $_ := .Values.probe.port }}
            {{- end }}
        "#},
        &[
            ("skipped", json!({"probe": true}), true),
            ("reached", json!({"enabled": true, "probe": true}), false),
            ("valid", json!({"enabled": true}), true),
        ],
    )
}

#[test]
fn a_serialized_type_error_cannot_execute_an_action_in_a_later_tpl() -> eyre::Result<()> {
    assert_cases(
        &json!({"source": false, "items": []}),
        indoc::indoc! {"
            {{- $decoded := fromYaml (toYaml .Values.source) }}
            {{- $_ := tpl (toYaml $decoded) . }}
            {{- range .Values.items }}{{ end }}
        "},
        &[
            ("inert error", json!({"items": false}), false),
            (
                "inert error with a valid range",
                json!({"source": false, "items": []}),
                true,
            ),
            ("inert map", json!({"source": {}, "items": false}), false),
            (
                "map repairs the range",
                json!({"source": {"run": "{{ $_ := set .Values \"items\" (list) }}"}, "items": false}),
                true,
            ),
        ],
    )
}

fn ranged_readonly_default_schema() -> eyre::Result<Value> {
    let values = indoc::indoc! {r#"
        flag: true
        rbac:
          create: true
        files:
          a.conf: |
            {{- if .Values.flag }}
            on
            {{- end }}
          b.conf: |
            name={{ include "law.name" . }}
    "#};
    let helpers = indoc::indoc! {r#"
        {{- define "law.name" -}}
        {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
        {{- define "law.render" -}}
        {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
        {{- if contains "{{" (toJson .value) }}
          {{- tpl $value .context }}
        {{- else }}
          {{- $value }}
        {{- end }}
        {{- end -}}
    "#};
    // Reverse lexical order executes `cm.yaml` before `aa-rbac.yaml`.
    let cm = indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cfg
        data:
          {{- range $k, $v := .Values.files }}
          {{ $k }}: |
            {{- include "law.render" (dict "value" $v "context" $) | nindent 4 }}
          {{- end }}
    "#};
    let rbac = indoc::indoc! {r"
        {{- if .Values.rbac.create }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: rbac
        {{- end }}
    "};
    super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
            "},
        ),
        ("values.yaml", values),
        ("templates/_helpers.tpl", helpers),
        ("templates/cm.yaml", cm),
        ("templates/aa-rbac.yaml", rbac),
    ])
}

/// Ranged `tpl` over chart-authored default programs that are proved read-only and `define`-free
/// (including through `typeIs "string" | ternary $v ($v | toYaml)`) preserves downstream facts on
/// defaults and plain overrides while still accepting repairing overrides, added keys, and
/// non-string map overrides (verified against Helm 4.2.3).
#[test]
fn ranged_readonly_default_tpl_programs_preserve_downstream_facts() -> eyre::Result<()> {
    let a_conf = indoc::indoc! {r"
        {{- if .Values.flag }}
        on
        {{- end }}
    "};
    let b_conf = "name={{ include \"law.name\" . }}\n";
    let schema = ranged_readonly_default_schema()?;
    let defaults = json!({
        "flag": true,
        "rbac": {"create": true},
        "files": {"a.conf": a_conf, "b.conf": b_conf},
    });
    let validator = jsonschema::validator_for(&schema)?;
    let repair = r#"{{ $_ := set .Values "rbac" (dict "create" false) }}"#;
    let cases = [
        ("defaults_valid", json!({}), true),
        ("defaults_bad_rbac", json!({"rbac": 123}), false),
        (
            "plain_override_bad_rbac",
            json!({"files": {"a.conf": "plain"}, "rbac": 123}),
            false,
        ),
        (
            "repair_override_bad_rbac",
            json!({"files": {"a.conf": repair}, "rbac": 123}),
            true,
        ),
        (
            "repair_added_key_bad_rbac",
            json!({"files": {"extra.conf": repair}, "rbac": 123}),
            true,
        ),
        (
            "repair_nonstring_map_bad_rbac",
            json!({"files": {"a.conf": {"k": repair}}, "rbac": 123}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A subchart's conditional opaque `tpl` under an unlowerable `*.global.*` guard must not fall
/// back to widening the shared `.Release` map and poisoning the root chart's `common.labels`-style
/// `toJson`/`tpl` checks on defaults (verified against Helm 4.2.3).
#[test]
fn subchart_conditional_global_opaque_tpl_does_not_widen_shared_release() -> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let root_tpl = indoc::indoc! {r#"
        {{- $labels := dict "instance" .Release.Name "managed" .Release.Service }}
        {{- if contains "{{" (toJson $labels) }}
          {{- $_ := tpl (toYaml $labels) $ }}
        {{- end }}
        {{- if .Values.networkPolicy.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: root
        {{- end }}
    "#};
    let sub_tpl = indoc::indoc! {r#"
        {{- if .Values.global.flag }}
        {{- $_ := tpl (join "" .Values.parts) $ }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: sub
    "#};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                global:
                  flag: false
                networkPolicy:
                  enabled: true
                sub:
                  enabled: true
            "},
        ),
        ("templates/root.yaml", root_tpl),
        ("charts/sub/Chart.yaml", sub_chart),
        ("charts/sub/values.yaml", "parts: []\n"),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let defaults = json!({
        "global": {"flag": false},
        "networkPolicy": {"enabled": true},
        "sub": {"enabled": true, "parts": []},
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        ("defaults_bad_np", json!({"networkPolicy": "bad"}), false),
        (
            "global_flag_empty_parts_bad_np",
            json!({"global": {"flag": true}, "networkPolicy": "bad"}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Exhausting `CallAlternatives` on a pure read-only function in a subchart must not widen the
/// shared `.Release` map (verified against Helm 4.2.3).
#[test]
fn call_alternatives_on_readonly_function_does_not_widen_shared_release() -> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let root_tpl = indoc::indoc! {r#"
        {{- $labels := dict "instance" .Release.Name }}
        {{- if contains "{{" (toJson $labels) }}
          {{- $_ := tpl (toYaml $labels) $ }}
        {{- end }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: root
        {{- end }}
    "#};
    let sub_tpl = indoc::indoc! {r#"
        {{- $s := printf "%s-%s-%s-%s-%s-%s-%s-%s" (ternary "a" "b" .Values.f1) (ternary "a" "b" .Values.f2) (ternary "a" "b" .Values.f3) (ternary "a" "b" .Values.f4) (ternary "a" "b" .Values.f5) (ternary "a" "b" .Values.f6) (ternary "a" "b" .Values.f7) (ternary "a" "b" .Values.f8) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ $s }}
    "#};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                target:
                  enabled: true
                sub:
                  enabled: true
            "},
        ),
        ("templates/root.yaml", root_tpl),
        ("charts/sub/Chart.yaml", sub_chart),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r"
                f1: true
                f2: true
                f3: true
                f4: true
                f5: true
                f6: true
                f7: true
                f8: true
            "},
        ),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let defaults = json!({
        "target": {"enabled": true},
        "sub": {
            "enabled": true,
            "f1": true, "f2": true, "f3": true, "f4": true,
            "f5": true, "f6": true, "f7": true, "f8": true,
        },
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        ("defaults_bad_target", json!({"target": "bad"}), false),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// An unquoted `tpl` over a dependency's `.Values.global.*` path projects the `action_free`
/// guard onto both root `global.*` and subchart `sub.global.*` sources (verified against Helm 4.2.3).
#[test]
fn dependency_global_tpl_validity_projects_ancestor_sources() -> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let sub_tpl = indoc::indoc! {r"
        {{- if .Values.global.existingSecret }}
        {{- $_ := tpl .Values.global.existingSecret $ }}
        {{- end }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: sub
        {{- end }}
    "};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                global: {}
                sub:
                  enabled: true
            "},
        ),
        ("charts/sub/Chart.yaml", sub_chart),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r"
                target:
                  enabled: true
            "},
        ),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let defaults = json!({
        "global": {},
        "sub": {
            "enabled": true,
            "target": {"enabled": true},
        },
    });
    let action = r#"{{- $_ := set .Values "target" (dict "enabled" true) -}}"#;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "bad_target_rejected",
            json!({"sub": {"target": "bad"}}),
            false,
        ),
        (
            "plain_global_secret_bad_target_rejected",
            json!({"global": {"existingSecret": "plain"}, "sub": {"target": "bad"}}),
            false,
        ),
        (
            "root_global_action_repairs",
            json!({"global": {"existingSecret": action}, "sub": {"target": "bad"}}),
            true,
        ),
        (
            "sub_global_action_repairs",
            json!({"sub": {"global": {"existingSecret": action}, "target": "bad"}}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Ranging over a guarded parenthesized `.Values.global.*` selector keeps the range's non-empty
/// guard and projects `action_free` across both root and subchart global sources (verified against
/// Helm 4.2.3).
#[test]
fn range_over_guarded_global_selector_keeps_range_guard() -> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let sub_tpl = indoc::indoc! {r"
        {{- range (($.Values.global).pullSecrets) }}
        {{- $_ := tpl . $ }}
        {{- end }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: sub
        {{- end }}
    "};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                global: {}
                sub:
                  enabled: true
            "},
        ),
        ("charts/sub/Chart.yaml", sub_chart),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r"
                target:
                  enabled: true
            "},
        ),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let defaults = json!({
        "global": {},
        "sub": {
            "enabled": true,
            "target": {"enabled": true},
        },
    });
    let action = r#"{{- $_ := set .Values "target" (dict "enabled" true) -}}"#;
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "bad_target_rejected",
            json!({"sub": {"target": "bad"}}),
            false,
        ),
        (
            "root_global_pull_secret_action_repairs",
            json!({"global": {"pullSecrets": [action]}, "sub": {"target": "bad"}}),
            true,
        ),
        (
            "sub_global_pull_secret_action_repairs",
            json!({"sub": {"global": {"pullSecrets": [action]}, "target": "bad"}}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A scalar chart default containing a read-only `{{ ... }}` action rendered through `toYaml | tpl`
/// preserves downstream constraints on defaults while accepting mutating user overrides (verified
/// against Helm 4.2.3).
#[test]
fn scalar_default_to_yaml_readonly_tpl_stays_valid_on_defaults() -> eyre::Result<()> {
    let defaults = json!({
        "config": "key: {{ .Release.Name }}\n",
        "target": {"enabled": true},
    });
    let template = indoc::indoc! {r"
        {{- $_ := tpl (.Values.config | toYaml) . }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cm
        {{- end }}
    "};
    let action = r#"{{- $_ := set .Values "target" (dict "enabled" true) -}}"#;
    assert_cases(
        &defaults,
        template,
        &[
            ("defaults_valid", json!({}), true),
            (
                "defaults_bad_target_rejected",
                json!({"target": "bad"}),
                false,
            ),
            (
                "plain_config_bad_target_rejected",
                json!({"config": "plain", "target": "bad"}),
                false,
            ),
            (
                "action_config_repairs_bad_target",
                json!({"config": action, "target": "bad"}),
                true,
            ),
        ],
    )
}

/// A subchart's defaults-active `ok: None` `tpl` confined to its own scope widens only that
/// subchart's own `.Values` subtree without poisoning shared `.Release` or appending a
/// defaults-false validity atom onto `sub`'s validity chain, so root templates reading
/// `.Release.Name` (Bitnami `common.labels.standard`) and root templates also reading
/// `.Values.sub.enabled` keep their downstream root requirements (matching `validity_scopes`'s
/// subchart isolation boundary).
#[test]
fn subchart_defaults_active_unknown_tpl_does_not_poison_root_release_labels() -> eyre::Result<()> {
    let parent_chart = indoc::indoc! {r"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: sub
            version: 0.1.0
            condition: sub.enabled
    "};
    let sub_chart = indoc::indoc! {r"
        apiVersion: v2
        name: sub
        version: 0.1.0
    "};
    let sub_helpers = indoc::indoc! {r#"
        {{- define "sub.cfg" -}}
        a: {{ .Values.val }}
        {{- end -}}
    "#};
    let sub_tpl = indoc::indoc! {r#"
        {{- range $k, $v := (include "sub.cfg" . | fromYaml) }}
        {{- $_ := tpl ($v | toString) $ }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: sub
    "#};
    let root_tpl = indoc::indoc! {r#"
        {{- $labels := dict "instance" .Release.Name }}
        {{- if contains "{{" (toJson $labels) }}
          {{- $_ := tpl (toYaml $labels) $ }}
        {{- end }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: root
        data:
          sub: {{ .Values.sub.enabled }}
        {{- end }}
    "#};
    let schema = super::r3b_laws::law_schema(&[
        ("Chart.yaml", parent_chart),
        (
            "values.yaml",
            indoc::indoc! {r"
                target:
                  enabled: true
                sub:
                  enabled: true
            "},
        ),
        ("templates/root.yaml", root_tpl),
        ("charts/sub/Chart.yaml", sub_chart),
        ("charts/sub/values.yaml", "val: hello\n"),
        ("charts/sub/templates/_helpers.tpl", sub_helpers),
        ("charts/sub/templates/sub.yaml", sub_tpl),
    ])?;
    let defaults = json!({
        "target": {"enabled": true},
        "sub": {"enabled": true, "val": "hello"},
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "defaults_bad_target_rejected",
            json!({"target": "bad"}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// `regexReplaceAll` with a brace-free literal replacement cannot synthesize a template action
/// opener `{{` from an action-free subject, so `tpl` on the result stays valid under
/// `AssumedActionFree` on the subject (verified against Helm 4.2.3).
#[test]
fn regex_replace_without_brace_stays_action_free() -> eyre::Result<()> {
    let tpl = indoc::indoc! {r#"
        {{- $s := regexReplaceAll "z" .Values.prefix "b" }}
        {{- $_ := tpl $s . }}
        {{- if .Values.target.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cm
        {{- end }}
    "#};
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: lawa
                version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r"
                prefix: foo
                target:
                  enabled: true
            "},
        ),
        ("templates/a.yaml", tpl),
    ])?;
    let defaults = json!({"prefix": "foo", "target": {"enabled": true}});
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "action_free_prefix_bad_target_rejected",
            json!({"target": "bad"}),
            false,
        ),
        (
            "tpl_prefix_mutates_and_repairs_bad_target",
            json!({
                "prefix": r#"{{ $_ := set .Values "target" (dict "enabled" true) }}"#,
                "target": "bad",
            }),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A `certain_flow_abort` proof whose aborting arms run before a later `tpl` on a surviving
/// `Normal` exit must not inherit that later `tpl`'s validity atom (verified against Helm 4.2.3).
#[test]
fn certain_flow_abort_not_polluted_by_later_tpl_on_surviving_exit() -> eyre::Result<()> {
    let tpl = indoc::indoc! {r#"
        {{- if eq .Values.mode "bad" }}
          {{- if regexMatch (printf "^%s$" .Values.mode) (toJson .Capabilities) }}
            {{- fail "arm1" }}
          {{- else }}
            {{- fail "arm2" }}
          {{- end }}
        {{- end }}
        {{- $_ := tpl .Values.custom . }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cm
    "#};
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: lawd
                version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r"
                mode: a
                custom: hello
            "},
        ),
        ("templates/d.yaml", tpl),
    ])?;
    let defaults = json!({"mode": "a", "custom": "hello"});
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "earlier_certain_abort_rejects_even_with_action_in_later_tpl",
            json!({"mode": "bad", "custom": "{{ .Release.Name }}"}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Repeated nil-strict map consumers on the same operand (such as `or (dig ...) (dig ...)`)
/// disjoin a first-call guard that does not mention the operand with a second-call guard gated on
/// `TypeIs(operand, "object")`. Specializing the disjunction under `Absent(operand)` preserves
/// the first call's absence abort instead of dropping it (verified against Helm 4.2.3).
#[test]
fn repeated_map_argument_retains_absence_abort_from_first_call() -> eyre::Result<()> {
    let tpl = indoc::indoc! {r#"
        {{- if .Values.enabled }}
        {{- if or (dig "a" "x" "" .Values.cfg) (dig "a" "y" "" .Values.cfg) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cm
        {{- end }}
        {{- end }}
    "#};
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: lawb
                version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r#"
                enabled: true
                cfg:
                  a:
                    x: ""
            "#},
        ),
        ("templates/b.yaml", tpl),
    ])?;
    let defaults = json!({"enabled": true, "cfg": {"a": {"x": ""}}});
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        ("cfg_deleted_rejected", json!({"cfg": null}), false),
        ("cfg_string_rejected", json!({"cfg": "bad"}), false),
        (
            "disabled_cfg_deleted_valid",
            json!({"enabled": false, "cfg": null}),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Long Kubernetes manifests (>128 output terms with many optional blocks, both loop-free and
/// with symbolic `range` loops) preserve tail Kubernetes destination constraints without
/// triggering `OutputBound[OutputTerms]` or `OutputBound[BudgetNodes]` (verified against Helm
/// 4.2.3).
fn long_deployment_chart(with_range: bool) -> eyre::Result<(vfs::VfsPath, Value)> {
    use std::fmt::Write as _;

    let mut values_yaml = String::new();
    let mut defaults_map = serde_json::Map::new();
    let mut optional_env = String::new();
    for index in 0..75 {
        writeln!(values_yaml, "opt{index}: false")?;
        writeln!(values_yaml, "val{index}: \"v{index}\"")?;
        defaults_map.insert(format!("opt{index}"), json!(false));
        defaults_map.insert(format!("val{index}"), json!(format!("v{index}")));
        optional_env.push_str(&indoc::formatdoc! {"
            {{{{- if .Values.opt{index} }}}}
                    - name: OPT_{index}
                      value: {{{{ .Values.val{index} | quote }}}}
            {{{{- end }}}}
        "});
    }
    values_yaml.push_str(indoc::indoc! {"
        extraArgs: {}
        affinity: {}
        enableServiceLinks: true
        tailLabel: ok
    "});
    defaults_map.insert("extraArgs".to_owned(), json!({}));
    defaults_map.insert("affinity".to_owned(), json!({}));
    defaults_map.insert("enableServiceLinks".to_owned(), json!(true));
    defaults_map.insert("tailLabel".to_owned(), json!("ok"));
    let range_block = if with_range {
        indoc::indoc! {"
            |        args:
            |        {{- range $k, $v := .Values.extraArgs }}
            |        - --{{ $k }}={{ $v }}
            |        {{- end }}
        "}
        .replace('|', "")
    } else {
        String::new()
    };
    let deployment = indoc::formatdoc! {"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: law
        spec:
          selector:
            matchLabels:
              app: law
          template:
            metadata:
              labels:
                app: law
            spec:
              containers:
              - name: main
                image: busybox:1.36
                env:
                - name: BASE
                  value: \"0\"
        {optional_env}{range_block}      {{{{- with .Values.affinity }}}}
              affinity:
                {{{{- toYaml . | nindent 8 }}}}
              {{{{- end }}}}
              enableServiceLinks: {{{{ .Values.enableServiceLinks }}}}
              schedulerName: {{{{ upper .Values.tailLabel | quote }}}}
    "};
    let chart_dir = vfs::VfsPath::new(vfs::MemoryFS::new());
    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc::indoc! {"
            apiVersion: v2
            name: law-outbound
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, &values_yaml)?;
    test_util::write(&chart_dir.join("templates/deployment.yaml")?, &deployment)?;
    Ok((chart_dir, Value::Object(defaults_map)))
}

#[test]
fn long_deployment_with_many_optional_blocks_keeps_tail_k8s_constraints() -> eyre::Result<()> {
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let crds = bundle.join("crds-catalog-cache");
    for with_range in [false, true] {
        let (chart_dir, defaults) = long_deployment_chart(with_range)?;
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
                crd_catalog_cache_dir: Some(crds.clone()),
                crd_override_dir: Some(crds.clone()),
                allow_net: false,
                ..Default::default()
            },
        });
        let schema = session.emit(crate::output::EmitRequest {
            reference_policy: crate::output::ReferencePolicy::SelfContained,
            output: crate::output::OutputPipelineOptions {
                strip_descriptions: false,
                minimize: true,
                definition_names: crate::output::DefinitionNames::Source,
            },
        })?;
        let validator = jsonschema::validator_for(&schema)?;
        let cases = [
            ("defaults_valid", json!({}), true),
            ("affinity_bool_rejected", json!({"affinity": true}), false),
            (
                "enable_service_links_int_rejected",
                json!({"enableServiceLinks": 0}),
                false,
            ),
            ("tail_label_int_rejected", json!({"tailLabel": 42}), false),
        ];
        let have = cases
            .iter()
            .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
            .collect::<Vec<_>>();
        let want = cases
            .iter()
            .map(|(label, _, renders)| (*label, *renders))
            .collect::<Vec<_>>();
        sim_assert_eq!(have: have, want: want, "with_range={with_range}\n{schema:#}");
    }
    Ok(())
}

fn k8s_provider_schema(files: &[(&str, &str)]) -> eyre::Result<Value> {
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let crds = bundle.join("crds-catalog-cache");
    let root = vfs::VfsPath::new(vfs::MemoryFS::new());
    for (relative, contents) in files {
        let path = root.join(relative)?;
        path.parent().create_dir_all()?;
        path.create_file()?.write_all(contents.as_bytes())?;
    }
    let session = crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: root.into(),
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
            crd_catalog_cache_dir: Some(crds.clone()),
            crd_override_dir: Some(crds),
            allow_net: false,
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

fn optional_tplvalues_render_chart() -> eyre::Result<Value> {
    k8s_provider_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: parent
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r"
                serviceAccount:
                  create: true
                  name: my-sa
                cmName: my-cm
                commonLabels: {}
                sub:
                  enabled: true
            "},
        ),
        (
            "templates/_helpers.tpl",
            indoc::indoc! {r#"
                {{- define "law.tplvalues.render" -}}
                {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
                {{- if contains "{{" (toJson .value) }}
                  {{- tpl $value .context }}
                {{- else }}
                  {{- $value }}
                {{- end }}
                {{- end -}}
            "#},
        ),
        (
            "templates/serviceaccount.yaml",
            indoc::indoc! {r#"
                {{- if .Values.serviceAccount.create }}
                apiVersion: v1
                kind: ServiceAccount
                metadata:
                  name: {{ .Values.serviceAccount.name }}
                  {{- if .Values.commonLabels }}
                  labels: {{- include "law.tplvalues.render" (dict "value" .Values.commonLabels "context" $) | nindent 4 }}
                  {{- end }}
                {{- end }}
            "#},
        ),
        (
            "templates/cm.yaml",
            indoc::indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  labels:
                    app: demo
                    {{- if .Values.commonLabels }}
                    {{- include "law.tplvalues.render" (dict "value" .Values.commonLabels "context" $) | nindent 4 }}
                    {{- end }}
                  name: {{ .Values.cmName }}
            "#},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r#"
                script: "{{ .Values.x }}"
                x: hello
            "#},
        ),
        (
            "charts/sub/templates/sub.yaml",
            indoc::indoc! {r"
                {{- $_ := tpl .Values.script . }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: sub
            "},
        ),
    ])
}

/// Optional root `tpl` helpers (such as Bitnami `common.tplvalues.render`) pass `$` to `tpl` only
/// on the `contains "{{"` arm already guarded by the root validity scope, so sibling subchart
/// defaults-active opaque `tpl` atoms must not poison root placements when `commonLabels` is empty
/// or action-free (map or string), while still accepting when root `tpl` actually runs and repairs
/// the value (verified against Helm 4.2.3).
#[test]
fn root_optional_tplvalues_render_does_not_inherit_unrelated_subchart_validity() -> eyre::Result<()>
{
    let schema = optional_tplvalues_render_chart()?;
    let defaults = json!({
        "serviceAccount": {"create": true, "name": "my-sa"},
        "cmName": "my-cm",
        "commonLabels": {},
        "sub": {"enabled": true, "script": "{{ .Values.x }}", "x": "hello"},
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "bad_sa_name_rejected_despite_subchart_tpl",
            json!({"serviceAccount": {"name": 1.5}}),
            false,
        ),
        (
            "bad_sa_name_with_action_free_string_labels_rejected",
            json!({"serviceAccount": {"name": 1.5}, "commonLabels": "foo: bar"}),
            false,
        ),
        (
            "bad_sa_name_with_action_free_map_labels_rejected",
            json!({"serviceAccount": {"name": 1.5}, "commonLabels": {"foo": "bar"}}),
            false,
        ),
        (
            "root_tpl_repairs_bad_cm_name_accepted",
            json!({
                "cmName": 1.5,
                "commonLabels": r#"{{ $_ := set .Values "cmName" "repaired" }}foo: bar"#,
            }),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// A root template that reads a subchart value only inside a local conditional block re-guards
/// that subchart's validity atoms under the block's condition: sibling root placements stay
/// enforced when the block is inactive, and subchart `tpl` repairs stay accepted when the block
/// is active (verified against Helm 4.2.3).
#[test]
fn conditional_subchart_read_reguards_subchart_validity_soundly() -> eyre::Result<()> {
    let schema = k8s_provider_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: parent
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r"
                rootName: my-cm
                useSub: false
                sub:
                  enabled: true
            "},
        ),
        (
            "templates/cm.yaml",
            indoc::indoc! {r"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: {{ .Values.rootName }}
                  {{- if .Values.useSub }}
                  annotations:
                    subTarget: {{ .Values.sub.target }}
                  {{- end }}
            "},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {r"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r#"
                script: "{{ .Values.target }}"
                target: ok
            "#},
        ),
        (
            "charts/sub/templates/sub.yaml",
            indoc::indoc! {r"
                {{- $_ := tpl .Values.script . }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: sub
            "},
        ),
    ])?;
    let defaults = json!({
        "rootName": "my-cm",
        "useSub": false,
        "sub": {"enabled": true, "script": "{{ .Values.target }}", "target": "ok"},
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "bad_root_name_rejected_when_subchart_block_inactive",
            json!({"rootName": 123, "useSub": false}),
            false,
        ),
        (
            "subchart_tpl_repairs_target_when_subchart_block_active",
            json!({
                "useSub": true,
                "sub": {
                    "script": r#"{{ $_ := set .Values "target" "repaired" }}"#,
                    "target": 123,
                },
            }),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Law (`opaque-tpl-1`): `include` emitting a `Select` of untyped values (as in
/// `external-dns.providerName`) formats via Go `fmt.Fprint` without stripping `<no value>`, so
/// `tpl (include ...)` retains downstream constraints on action-free inputs while remaining sound
/// when a template action mutates `.Values` (verified against Helm 4.2.3).
#[test]
fn include_select_untyped_values_into_tpl_matches_helm() -> eyre::Result<()> {
    let defaults = json!({
        "provider": {"name": "aws"},
        "target": "ok",
    });
    let helpers = indoc::indoc! {r#"
        {{- define "providerName" -}}
        {{- if eq (typeOf .Values.provider) "string" -}}
        {{- .Values.provider -}}
        {{- else -}}
        {{- .Values.provider.name -}}
        {{- end -}}
        {{- end -}}
    "#};
    let cm = indoc::indoc! {r#"
        {{- $p := tpl (include "providerName" .) $ -}}
        {{- if not (kindIs "string" .Values.target) -}}{{- fail "bad target" -}}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          p: {{ $p | quote }}
          t: {{ .Values.target | quote }}
    "#};
    assert_chart_cases(
        &defaults,
        &[
            ("templates/_helpers.tpl", helpers),
            ("templates/cm.yaml", cm),
        ],
        &[
            ("defaults_valid", json!({}), true),
            ("bad_target_aborts", json!({"target": 123}), false),
            (
                "provider_string_bad_target_aborts",
                json!({"provider": "aws", "target": 123}),
                false,
            ),
            (
                "provider_name_tpl_repairs_target",
                json!({
                    "provider": {"name": r#"{{ $_ := set .Values "target" "repaired" }}aws"#},
                    "target": 123,
                }),
                true,
            ),
            (
                "provider_string_tpl_repairs_target",
                json!({
                    "provider": r#"{{ $_ := set .Values "target" "repaired" }}aws"#,
                    "target": 123,
                }),
                true,
            ),
            (
                "provider_name_marker_inert_bad_target_aborts",
                json!({
                    "provider": {"name": r#"{<no value>{ $_ := set .Values "target" "repaired" }}"#},
                    "target": 123,
                }),
                false,
            ),
        ],
    )
}

/// Law (`opaque-tpl-1`): merging a dict containing a `Select` of strings (`semver` `printf` vs
/// literal fallback) through `toYaml | fromYaml | merge` and back into `tpl` (as in Bitnami
/// `common.images.version` + `common.tplvalues.merge` + `common.labels.standard`) preserves
/// non-map and action-free proof across the round-trip (verified against Helm 4.2.3).
#[test]
fn merge_select_strings_and_yaml_roundtrip_into_tpl_matches_helm() -> eyre::Result<()> {
    let defaults = json!({
        "tag": "1.5.1-debian-12-r0",
        "labels": {},
        "target": "ok",
    });
    let helpers = indoc::indoc! {r#"
        {{- define "imgVer" -}}
        {{- $t := .Values.tag | toString -}}
        {{- if regexMatch `^([0-9]+)(\.[0-9]+)?(\.[0-9]+)?(-([0-9A-Za-z\-]+(\.[0-9A-Za-z\-]+)*))?$` $t -}}
        {{- $v := semver $t -}}
        {{- printf "%d.%d.%d" $v.Major $v.Minor $v.Patch -}}
        {{- else -}}
        {{- print "0.0.0" -}}
        {{- end -}}
        {{- end -}}
        {{- define "renderVal" -}}
        {{- $v := typeIs "string" .value | ternary .value (.value | toYaml) -}}
        {{- if contains "{{" (toJson .value) -}}
        {{- tpl $v .context -}}
        {{- else -}}
        {{- $v -}}
        {{- end -}}
        {{- end -}}
        {{- define "mergeVals" -}}
        {{- $dst := dict -}}
        {{- range .values -}}
        {{- $dst = include "renderVal" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
        {{- end -}}
        {{- $dst | toYaml -}}
        {{- end -}}
    "#};
    let cm = indoc::indoc! {r#"
        {{- $ver := dict "ver" (include "imgVer" .) -}}
        {{- $m1 := include "mergeVals" (dict "values" (list .Values.labels $ver) "context" .) -}}
        {{- $m2 := include "mergeVals" (dict "values" (list $m1 (dict "app" "demo")) "context" .) -}}
        {{- if not (kindIs "string" .Values.target) -}}{{- fail "bad target" -}}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          out: {{ $m2 | quote }}
    "#};
    assert_chart_cases(
        &defaults,
        &[
            ("templates/_helpers.tpl", helpers),
            ("templates/cm.yaml", cm),
        ],
        &[
            ("defaults_semver_tag_valid", json!({}), true),
            (
                "semver_tag_bad_target_aborts",
                json!({"target": 123}),
                false,
            ),
            (
                "non_semver_tag_bad_target_aborts",
                json!({"tag": "latest", "target": 123}),
                false,
            ),
            (
                "labels_tpl_repairs_target",
                json!({
                    "labels": {"a": r#"{{ $_ := set .Values "target" "repaired" }}"#},
                    "target": 123,
                }),
                true,
            ),
        ],
    )
}

/// Law (`opaque-tpl-1`): YAML 1.1 normalizes U+0085 (NEL) to `\n` during `toYaml | fromYaml`, so
/// `CodecRoundTrip` must not assume byte-for-byte equality and falsely reject strings containing
/// NEL when a template fails only on equality (verified against Helm 4.2.3).
#[test]
fn yaml_roundtrip_does_not_falsely_reject_nel_inequality() -> eyre::Result<()> {
    let defaults = json!({"s": "hello"});
    let helpers = indoc::indoc! {r#"
        {{- define "echo" -}}{{ .Values.s }}{{- end -}}
    "#};
    let cm = indoc::indoc! {r#"
        {{- $rt := dict "k" (include "echo" .) | toYaml | fromYaml -}}
        {{- if eq $rt.k .Values.s -}}{{- fail "equal" -}}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
    "#};
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
            "},
        ),
        ("values.yaml", &serde_json::to_string(&defaults)?),
        ("templates/_helpers.tpl", helpers),
        ("templates/cm.yaml", cm),
    ])?;
    let validator = jsonschema::validator_for(&schema)?;
    sim_assert_eq!(
        have: validator.is_valid(&coalesced(&defaults, &json!({"s": "a\u{0085}b"}))),
        want: true,
        "{schema:#}"
    );
    Ok(())
}

/// Law (`opaque-tpl-1`): a subchart `OpaqueTpl` whose `reach => ok` is false on `chart_defaults()`
/// (for example after one branch widened the subchart's `.Values` and rejoined before a later
/// `tpl`) widens only that subchart instead of appending a default-false atom that disables
/// unrelated root constraints (verified against Helm 4.2.3).
#[test]
fn subchart_default_false_ok_widens_subchart_without_disabling_root() -> eyre::Result<()> {
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: law
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r#"
                rootTarget: ok
                sub: {enabled: true, customUser: appuser, keyName: secretVal, nameOverride: "", secretVal: ""}
            "#},
        ),
        (
            "templates/root.yaml",
            indoc::indoc! {r#"
                {{- if not (kindIs "string" .Values.rootTarget) -}}{{- fail "bad rootTarget" -}}{{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: root
                data:
                  t: {{ .Values.rootTarget | quote }}
            "#},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            r#"{customUser: "", keyName: secretVal, nameOverride: "", secretVal: ""}"#,
        ),
        (
            "charts/sub/templates/sub.yaml",
            indoc::indoc! {r#"
                {{- if and .Values.customUser (ne .Values.customUser "postgres") }}
                {{- $v := index .Values (printf "%s" .Values.keyName) }}
                {{- if $v }}{{- $_ := tpl ($v | toString) $ }}{{- end }}
                {{- end }}
                {{- $lbl := default "sub" .Values.nameOverride }}
                {{- if contains "{{" (toJson (dict "n" $lbl)) }}
                {{- $_ := tpl $lbl $ }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: sub
            "#},
        ),
    ])?;
    let defaults = json!({
        "rootTarget": "ok",
        "sub": {
            "enabled": true,
            "customUser": "appuser",
            "keyName": "secretVal",
            "nameOverride": "",
            "secretVal": "",
        },
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        ("defaults_valid", json!({}), true),
        ("bad_root_target_aborts", json!({"rootTarget": 123}), false),
        (
            "sub_disabled_bad_root_target_aborts",
            json!({"sub": {"enabled": false}, "rootTarget": 123}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

fn subchart_widening_law_schema(sub_body: &str) -> eyre::Result<serde_json::Value> {
    super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {"
                sub:
                  widen: true
                  first: ''
                  second: ''
                  flag: false
                  nested:
                    flag: false
            "},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {"
                widen: true
                first: ''
                second: ''
                flag: false
                nested:
                  flag: false
            "},
        ),
        (
            "charts/sub/templates/_helpers.tpl",
            indoc::indoc! {r#"
                {{- define "sub.hx" -}}{{ b64dec .Values.first }}{{- end -}}
                {{- define "sub.hy" -}}{{ b64dec .Values.second }}{{- end -}}
            "#},
        ),
        ("charts/sub/templates/cm.yaml", sub_body),
    ])
}

/// Law (`review-fix-1` #1 + `Layers::is_widened_under`): after an earlier opaque `tpl` widens a
/// subchart's `.Values`, exact field writes (`set .Values "flag" true`), nested writes
/// (`set .Values.nested "flag" true`), or `merge` layers written since must still be widened by a
/// later opaque `tpl` (verified against Helm 4.2.3).
#[test]
fn set_then_tpl_after_subchart_widening_does_not_falsely_reject() -> eyre::Result<()> {
    let defaults = json!({
        "sub": {
            "widen": true,
            "first": "",
            "second": "",
            "flag": false,
            "nested": {"flag": false},
        }
    });
    // Base64 of `{{ $_ := set .Values "flag" false }}` and `{{ $_ := set .Values.nested "flag" false }}`.
    let repair_direct = "e3sgJF8gOj0gc2V0IC5WYWx1ZXMgImZsYWciIGZhbHNlIH19";
    let repair_nested = "e3sgJF8gOj0gc2V0IC5WYWx1ZXMubmVzdGVkICJmbGFnIiBmYWxzZSB9fQ==";
    for (label, body, repair) in [
        (
            "direct set-then-tpl",
            indoc::indoc! {r#"
                {{- $w := .Values.widen }}
                {{- if $w }}{{- $_ := tpl (include "sub.hx" .) $ }}{{- end }}
                {{- if $w }}
                {{- $_ := set .Values "flag" true }}
                {{- $_ := tpl (include "sub.hy" .) $ }}
                {{- if .Values.flag }}{{- fail "flag still true" }}{{- end }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
            repair_direct,
        ),
        (
            "nested set-then-tpl",
            indoc::indoc! {r#"
                {{- $w := .Values.widen }}
                {{- $_ := .Values.nested.flag }}
                {{- if $w }}{{- $_ := tpl (include "sub.hx" .) $ }}{{- end }}
                {{- if $w }}
                {{- $_ := set .Values.nested "flag" true }}
                {{- $_ := tpl (include "sub.hy" .) $ }}
                {{- if .Values.nested.flag }}{{- fail "nested flag still true" }}{{- end }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
            repair_nested,
        ),
        (
            "merge-then-tpl",
            indoc::indoc! {r#"
                {{- $w := .Values.widen }}
                {{- if $w }}{{- $_ := tpl (include "sub.hx" .) $ }}{{- end }}
                {{- if $w }}
                {{- $_ := mergeOverwrite .Values (dict "flag" true) }}
                {{- $_ := tpl (include "sub.hy" .) $ }}
                {{- if .Values.flag }}{{- fail "merged flag still true" }}{{- end }}
                {{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
            repair_direct,
        ),
    ] {
        let schema = subchart_widening_law_schema(body)?;
        let validator = jsonschema::validator_for(&schema)?;
        sim_assert_eq!(
            have: validator.is_valid(&coalesced(&defaults, &json!({"sub": {"second": repair}}))),
            want: true,
            "{label} after widening must not falsely reject valid repair: {schema:#}"
        );
    }
    Ok(())
}

/// Law (`review-fix-1` #2): ranged default-program recovery must require certified branch coverage
/// (not `Coverage::Partial` "possible" predicates like `Capabilities.APIVersions.Has` or the
/// uncertified `no` arm of `typeIs "string"`) before claiming a ranged default is read-only
/// (verified against Helm 4.2.3).
#[test]
fn ranged_default_tpl_requires_certified_branch_coverage() -> eyre::Result<()> {
    let defaults = json!({
        "locked": false,
        "programs": {"a": r#"{{ $_ := pick .Values "locked" }}"#},
    });
    for (label, template) in [
        (
            "capabilities_replace",
            indoc::indoc! {r#"
                {{- range $k, $_ := .Values.programs }}
                {{- $p := index $.Values.programs $k }}
                {{- $q := $.Capabilities.APIVersions.Has "x/v1" | ternary (replace "pick" "unset" $p) $p }}
                {{- $_ := tpl $q $ }}
                {{- end }}
                {{- if .Values.locked }}{{- fail "locked" }}{{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
        ),
        (
            "type_is_string_replace",
            indoc::indoc! {r#"
                {{- range $k, $_ := .Values.programs }}
                {{- $p := index $.Values.programs $k }}
                {{- $q := typeIs "string" $p | ternary (replace "pick" "unset" $p) $p }}
                {{- $_ := tpl $q $ }}
                {{- end }}
                {{- if .Values.locked }}{{- fail "locked" }}{{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
        ),
    ] {
        let schema = super::r3b_laws::law_schema(&[
            (
                "Chart.yaml",
                indoc::indoc! {"
                    apiVersion: v2
                    name: law
                    version: 0.1.0
                "},
            ),
            ("values.yaml", &serde_json::to_string(&defaults)?),
            ("templates/cm.yaml", template),
        ])?;
        let validator = jsonschema::validator_for(&schema)?;
        sim_assert_eq!(
            have: validator.is_valid(&coalesced(&defaults, &json!({"locked": true}))),
            want: true,
            "{label}: Helm renders with locked=true when replace turns pick into unset: {schema:#}"
        );
    }
    Ok(())
}

/// Law (`review-fix-1` #7): a validity atom with `ok = None` nested inside a disjunctive/conjunctive
/// `Widen` condition must still narrow (not be dropped as valid), matching top-level validity
/// encoding (verified against Helm 4.2.3).
#[test]
fn nested_validity_atom_without_ok_under_widen_does_not_falsely_reject() -> eyre::Result<()> {
    let defaults = json!({
        "a": false,
        "b": false,
        "x": "",
        "target": "ok",
    });
    let helpers = indoc::indoc! {r#"
        {{- define "r7.hx" -}}{{ regexReplaceAll "ZZZ" .Values.x "" }}{{- end -}}
    "#};
    let cm = indoc::indoc! {r#"
        {{- if or .Values.a .Values.b }}
        {{- $_ := tpl (include "r7.hx" .) . }}
        {{- end }}
        {{- if or .Values.a .Values.b }}
        {{- if not (kindIs "string" .Values.target) }}{{- fail "bad target" }}{{- end }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: ok
    "#};
    assert_chart_cases(
        &defaults,
        &[
            ("templates/_helpers.tpl", helpers),
            ("templates/cm.yaml", cm),
        ],
        &[
            ("defaults_valid", json!({}), true),
            (
                "a_true_x_repairs_target_renders",
                json!({
                    "a": true,
                    "x": r#"{{ $_ := set .Values "target" "ok" }}"#,
                    "target": 123,
                }),
                true,
            ),
        ],
    )
}

/// Law (`review-fix-1` #8): `FilePlacement::seal` must conjoin `file_survival_predicate` into
/// direct failure proofs so an exit whose `path_predicate()` over-covers `file_survival_predicate`
/// cannot reject documents that take a disjoint valid sibling exit (verified against Helm 4.2.3).
#[test]
fn file_placement_seal_conjoins_file_survival_condition() -> eyre::Result<()> {
    let defaults = json!({
        "safe": true,
        "x": "foo",
    });
    // Two continuing exits with disjoint `file_survival_predicate`s (`!safe` vs `safe`) where the
    // broken arm's `safe=false` link is a `Survival` link (omitted from `path_predicate()`), while
    // `define` keeps the two exits distinct at `FilePlacement::seal`.
    let cm = indoc::indoc! {r#"
        {{- if .Capabilities.APIVersions.Has "x/v1" }}
          {{- if .Values.safe }}{{- fail "early" }}{{- end }}
          {{- define "r8.arm" }}a{{- end }}
        k: [
        {{- else }}
          {{- if .Values.safe }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: ok
          {{- else }}{{- fail "other" }}{{- end }}
        {{- end }}
    "#};
    assert_chart_cases(
        &defaults,
        &[("templates/cm.yaml", cm)],
        &[("safe_true_renders_without_x_v1", json!({}), true)],
    )
}

fn shared_nested_global_law_schema() -> eyre::Result<serde_json::Value> {
    super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r#"
                rootTarget: ok
                global:
                  imageRegistry: docker.io
                  storageClass: null
                  a:
                    scalar: orig
                    b:
                      flag: orig
                    emptied:
                      k: orig
                sub:
                  enabled: true
                  x: '{{ $_ := set .Values.global.a.b "flag" "repaired" }}{{ $_ := unset .Values.global.a.emptied "k" }}'
            "#},
        ),
        (
            "templates/b.yaml",
            indoc::indoc! {r#"
                {{- if eq .Values.global.a.b.flag "orig" }}{{- fail "still orig" }}{{- end }}
                {{- if .Values.global.a.emptied }}{{- fail "still nonempty" }}{{- end }}
                {{- if .Values.global.storageClass }}
                {{- if eq "-" .Values.global.storageClass }}{{- end }}
                {{- end }}
                {{- if not (kindIs "string" .Values.rootTarget) }}{{- fail "bad rootTarget" }}{{- end }}
                {{- if not (kindIs "string" .Values.global.imageRegistry) }}{{- fail "bad imageRegistry" }}{{- end }}
                {{- if not (kindIs "string" .Values.global.a.scalar) }}{{- fail "bad depth3 scalar" }}{{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {"
                enabled: true
                x: ''
            "},
        ),
        (
            "charts/sub/templates/_helpers.tpl",
            indoc::indoc! {r#"
                {{- define "sub.hx" -}}{{ regexReplaceAll "ZZZ" .Values.x "" }}{{- end -}}
            "#},
        ),
        (
            "charts/sub/templates/a.yaml",
            indoc::indoc! {r#"
                {{- if .Values.enabled }}{{- $_ := tpl (include "sub.hx" .) $ }}{{- end }}
            "#},
        ),
    ])
}

/// Law (`review-fix-1` #9): Helm's `coalesceGlobals` (`coalesceTables`) creates fresh maps for
/// `global` (depth 1) and `global.<k1>` (depth 2) while copying entries of `global.<k1>` one level
/// deep, so maps at depth >= 3 (`global.<k1>.<k2>...`) are shared across parent and sibling charts
/// while depth-2 `global.<k1>` maps/entries (header & interior) and depth-3 headers remain
/// isolated per chart instance (verified against Helm 4.2.3).
#[test]
fn subchart_tpl_widening_tracks_shared_nested_global_maps() -> eyre::Result<()> {
    let schema = shared_nested_global_law_schema()?;
    let defaults = json!({
        "rootTarget": "ok",
        "global": {
            "imageRegistry": "docker.io",
            "storageClass": null,
            "a": {
                "scalar": "orig",
                "b": {"flag": "orig"},
                "emptied": {"k": "orig"},
            },
        },
        "sub": {
            "enabled": true,
            "x": r#"{{ $_ := set .Values.global.a.b "flag" "repaired" }}{{ $_ := unset .Values.global.a.emptied "k" }}"#,
        },
    });
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        (
            "defaults_sub_repairs_shared_global_renders",
            json!({}),
            true,
        ),
        (
            "sub_disabled_root_sees_orig_aborts",
            json!({"sub": {"enabled": false}}),
            false,
        ),
        (
            "unrelated_root_target_still_rejected",
            json!({"rootTarget": 123}),
            false,
        ),
        (
            "shallow_global_scalar_still_rejected",
            json!({"global": {"imageRegistry": 123}}),
            false,
        ),
        (
            "depth2_global_map_eq_string_still_rejected",
            json!({"global": {"storageClass": {"name": "standard"}}}),
            false,
        ),
        (
            "depth3_global_scalar_header_still_rejected",
            json!({"global": {"a": {"scalar": 123}}}),
            false,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

const RENDERED_SHALLOW_GLOBAL_DEPLOY: &str = indoc::indoc! {r#"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: root-deploy
    spec:
      replicas: {{ .Values.global.replicas }}
      selector:
        matchLabels:
          app: root
      template:
        metadata:
          labels:
            app: root
        spec:
          containers:
            - name: app
              image: nginx
    ---
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: nested-deploy
    spec:
      replicas: {{ .Values.global.nested.replicas }}
      selector:
        matchLabels:
          app: nested
      template:
        metadata:
          labels:
            app: nested
        spec:
          containers:
            - name: app
              image: nginx
    ---
    {{- if .Values.global.nested.secretName }}
    {{- if not (kindIs "string" .Values.rootTarget) }}{{- fail "bad rootTarget" }}{{- end }}
    {{- end }}
    {{- if eq (index .Values.global.items 0).flag "bad" }}{{- fail "bad item" }}{{- end }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: root-cm
    data:
      items: |
    {{ toYaml .Values.global.items | indent 4 }}
"#};

fn rendered_shallow_global_law_schema() -> eyre::Result<serde_json::Value> {
    super::r3b_laws::provider_law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
                    condition: sub.enabled
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r#"
                rootTarget: ok
                global:
                  replicas: 1
                  nested:
                    replicas: 1
                    secretName: ""
                  items:
                    - flag: ok
                sub:
                  enabled: true
                  x: ""
            "#},
        ),
        ("templates/deploy.yaml", RENDERED_SHALLOW_GLOBAL_DEPLOY),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {"
                enabled: true
                x: ''
            "},
        ),
        (
            "charts/sub/templates/_helpers.tpl",
            indoc::indoc! {r#"
                {{- define "sub.hx" -}}{{ b64dec .Values.x }}{{- end -}}
            "#},
        ),
        (
            "charts/sub/templates/a.yaml",
            indoc::indoc! {r#"
                {{- if .Values.enabled }}{{- $_ := tpl (include "sub.hx" .) $ }}{{- end }}
            "#},
        ),
    ])
}

/// Law (`review-fix-2` 3a): a rendered or guarded read of a `global` path at depth 1..=3
/// (`global`, `global.<k1>`, `global.<k1>.<k2>`) only observes a foreign subchart's shared-global
/// mutation when the value at that path is itself a container (`object` at depth 1; `object | array`
/// for deep reads at depth 2..=3; `object` for shallow interior reads at depth 3). Scalar values at
/// depth <= 3 are isolated per chart instance under Helm's `coalesceGlobals`, so K8s and template
/// constraints on them must remain active (verified against Helm 4.2.3).
#[test]
fn rendered_shallow_global_scalars_keep_claims_while_shared_containers_widen() -> eyre::Result<()> {
    let schema = rendered_shallow_global_law_schema()?;
    let defaults = json!({
        "rootTarget": "ok",
        "global": {
            "replicas": 1,
            "nested": {
                "replicas": 1,
                "secretName": "",
            },
            "items": [{"flag": "ok"}],
        },
        "sub": {
            "enabled": true,
            "x": "",
        },
    });
    let validator = jsonschema::validator_for(&schema)?;
    // Base64 of `{{ $_ := set (index .Values.global.items 0) "flag" "ok" }}`.
    let repair_item =
        "e3sgJF8gOj0gc2V0IChpbmRleCAuVmFsdWVzLmdsb2JhbC5pdGVtcyAwKSAiZmxhZyIgIm9rIiB9fQ==";
    let cases = [
        ("defaults_valid", json!({}), true),
        (
            "depth2_rendered_scalar_replicas_rejected",
            json!({"global": {"replicas": "abc"}}),
            false,
        ),
        (
            "depth3_rendered_scalar_replicas_rejected",
            json!({"global": {"nested": {"replicas": "abc"}}}),
            false,
        ),
        (
            "depth3_scalar_truthy_keeps_root_target_rejection",
            json!({"rootTarget": 123, "global": {"nested": {"secretName": "my-sec"}}}),
            false,
        ),
        (
            "depth2_slice_of_map_repaired_by_subchart_renders",
            json!({
                "global": {"items": [{"flag": "bad"}]},
                "sub": {"x": repair_item},
            }),
            true,
        ),
    ];
    let have = cases
        .iter()
        .map(|(label, overlay, _)| (*label, validator.is_valid(&coalesced(&defaults, overlay))))
        .collect::<Vec<_>>();
    let want = cases
        .iter()
        .map(|(label, _, renders)| (*label, *renders))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want, "{schema:#}");
    Ok(())
}

/// Law (`review-fix-2` 3b): `tpl_context_already_widened` must scan the same reachable object set
/// that `widen_instance_values` widens, including template-created `dict`s stored under `.Values`
/// that have no input path. Setting a field on such a dict between two opaque `tpl` calls must
/// cause the second `tpl` to widen it instead of keeping the exact write and falsely rejecting a
/// valid repair (verified against Helm 4.2.3).
#[test]
fn template_dict_stored_in_subchart_values_widens_after_second_tpl() -> eyre::Result<()> {
    let schema = super::r3b_laws::law_schema(&[
        (
            "Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: sub
                    version: 0.1.0
            "},
        ),
        (
            "values.yaml",
            indoc::indoc! {r#"
                sub:
                  first: ""
                  second: ""
            "#},
        ),
        (
            "charts/sub/Chart.yaml",
            indoc::indoc! {"
                apiVersion: v2
                name: sub
                version: 0.1.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc::indoc! {r#"
                first: ""
                second: ""
            "#},
        ),
        (
            "charts/sub/templates/_helpers.tpl",
            indoc::indoc! {r#"
                {{- define "sub.hx" -}}{{ b64dec .Values.first }}{{- end -}}
                {{- define "sub.hy" -}}{{ .Values.second }}{{- end -}}
            "#},
        ),
        (
            "charts/sub/templates/cm.yaml",
            indoc::indoc! {r#"
                {{- $d := dict "flag" false }}{{- $_ := set .Values "cfg" $d }}
                {{- $_ := tpl (include "sub.hx" .) $ }}
                {{- $_ := set $d "flag" true }}
                {{- $_ := tpl (include "sub.hy" .) $ }}
                {{- if $d.flag }}{{- fail "flag" }}{{- end }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: ok
            "#},
        ),
    ])?;
    let defaults = json!({
        "sub": {
            "first": "",
            "second": "",
        }
    });
    let validator = jsonschema::validator_for(&schema)?;
    sim_assert_eq!(
        have: validator.is_valid(&coalesced(
            &defaults,
            &json!({"sub": {"second": r#"{{ $_ := set .Values.cfg "flag" false }}"#}}),
        )),
        want: true,
        "second tpl can clear template-created dict stored under .Values.cfg: {schema:#}"
    );
    Ok(())
}
