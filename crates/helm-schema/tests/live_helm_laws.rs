//! Laws whose judge is pinned Helm itself: every expectation is computed, none is written down.

use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use helm_schema_test_support::helm::adjudication::{
    KUBERNETES_RELEASE, KubernetesVerdict, OfflineKubernetesValidator, PinnedHelmChart,
};
use helm_schema_test_support::helm::invocation::HelmRunner;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use vfs::{PhysicalFS, VfsPath};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guard {
    /// The schema must refuse everything Helm refuses.
    Exact,
    /// The schema must refuse nothing Helm accepts.
    Widened,
    /// Like [`Self::Widened`], for a guard that holds only inside a cluster.
    Offline,
}

struct Chart {
    name: String,
    files: Vec<(&'static str, String)>,
    guard: Guard,
    documents: Vec<Value>,
}

const PARENT: &str = "{apiVersion: v2, name: law, version: 1.0.0}\n";
const CONFIG_MAP: &str = "{apiVersion: v1, kind: ConfigMap, metadata: {name: x}}\n";

/// `base` with the entries of `more` added.
fn with(base: &Value, more: &Value) -> Value {
    let mut entries = base.as_object().cloned().unwrap_or_default();
    entries.extend(more.as_object().cloned().unwrap_or_default());
    Value::Object(entries)
}

/// `member` as the only member of a list and of a map.
fn collections(member: &Value) -> [Value; 2] {
    [json!([member]), json!({ "only": member })]
}

/// The compared and called values never fit the operation that reads them.
const FAILURES: [(&str, &str); 3] = [
    ("failed", r#"{{ fail "x" }}"#),
    ("compared", r#"{{ if eq .bad "a" }}{{ end }}"#),
    ("called", "{{ $_ := upper .bad }}"),
];

/// A loop over each failure's own collection that runs it on every bad member under `condition`.
fn guarded_loops(condition: &str) -> String {
    FAILURES
        .iter()
        .map(|(key, failure)| {
            format!(
                "{{{{- range .Values.{key} }}}}{{{{ if and ({condition}) .bad }}}}{failure}{{{{ end }}}}{{{{ end }}}}\n"
            )
        })
        .collect::<Vec<_>>()
        .concat()
}

/// A manifest under `condition` that prints the members of a list and asks nothing else of them.
fn printed_list(condition: &str) -> String {
    formatdoc! {"
        ---
        {{{{- if {condition} }}}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: listed
        data:
          members: |
          {{{{- range .Values.listed }}}}
            {{{{ . }}}}
          {{{{- end }}}}
        {{{{- end }}}}
    "}
}

/// Gates of every type, with a non-empty and an empty default, before a failure inside a loop, the
/// same failure outside one, and an incompatible destination.
fn gated_charts() -> Vec<Chart> {
    let port = indoc! {"
        {{- if .Values.gate }}
        apiVersion: v1
        kind: Service
        metadata:
          name: x
        spec:
          ports:
          - port: {{ .Values.port }}
        {{- end }}
    "};
    let template = [
        &guarded_loops("$.Values.gate"),
        "{{- if .Values.gate }}{{ if .Values.bad }}{{ fail \"x\" }}{{ end }}{{ end }}\n",
        port,
    ]
    .concat();

    let mut documents = vec![json!({}), json!({"bad": true}), json!({"port": "none"})];
    for (key, _) in FAILURES {
        for member in [json!({"bad": [1]}), json!({"bad": null})] {
            documents.extend(collections(&member).map(|members| json!({ (key): members })));
        }
    }
    [
        (
            "map",
            json!({"on": true}),
            json!({}),
            json!({"on": null}),
            json!({"other": 1}),
        ),
        ("list", json!(["a"]), json!([]), json!([]), json!(["b"])),
        ("string", json!("a"), json!(""), json!(""), json!("b")),
        ("number", json!(1), json!(0), json!(0), json!(2)),
        (
            "boolean",
            json!(true),
            json!(false),
            json!(false),
            json!(true),
        ),
        ("null", json!(null), json!(null), json!(null), json!("b")),
    ]
    .into_iter()
    .flat_map(|(kind, full, empty, off, on)| {
        let gates = [json!({}), json!({ "gate": off }), json!({ "gate": on })];
        let documents = gates
            .iter()
            .flat_map(|gate| documents.iter().map(|document| with(gate, document)))
            .collect::<Vec<_>>();
        [("full", full), ("empty", empty)].map(|(state, gate)| Chart {
            name: format!("{state} {kind} gate"),
            files: vec![
                ("Chart.yaml", PARENT.to_owned()),
                (
                    "values.yaml",
                    json!({
                        "gate": gate, "bad": false, "port": 80,
                        "failed": [], "compared": [], "called": [],
                    })
                    .to_string(),
                ),
                ("templates/x.yaml", template.clone()),
            ],
            guard: Guard::Exact,
            documents: documents.clone(),
        })
    })
    .collect()
}

/// A guard with facts on which it holds and facts on which it does not.
struct GuardCase {
    guard: Guard,
    condition: &'static str,
    on: Value,
    off: Value,
}

/// Guards from exactly stated to impossible to state.
fn guard_cases() -> Vec<GuardCase> {
    vec![
        GuardCase {
            guard: Guard::Exact,
            condition: "$.Values.gate",
            on: json!({"gate": {"a": 1}}),
            off: json!({"gate": {"on": null}}),
        },
        GuardCase {
            guard: Guard::Exact,
            condition: "not $.Values.gate",
            on: json!({"gate": {"on": null}}),
            off: json!({}),
        },
        GuardCase {
            guard: Guard::Exact,
            condition: r#"eq $.Values.text "on""#,
            on: json!({"text": "on"}),
            off: json!({"text": "off"}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: "gt (len $.Values.text) 3",
            on: json!({"text": "four"}),
            off: json!({"text": "one"}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: "gt (int $.Values.text) 5",
            on: json!({"text": "7"}),
            off: json!({"text": "3"}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: r#"regexMatch "^\\p{Greek}$" $.Values.text"#,
            on: json!({"text": "\u{3b1}"}),
            off: json!({"text": "a"}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: r#"hasPrefix "0" (sha256sum $.Values.text)"#,
            on: json!({"text": "s"}),
            off: json!({"text": "a"}),
        },
        GuardCase {
            guard: Guard::Offline,
            condition: r#"and $.Values.gate (lookup "v1" "Secret" "a" "b")"#,
            on: json!({}),
            off: json!({"gate": {"on": null}}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: r#"or $.Values.gate (hasPrefix "0" (sha256sum $.Values.text))"#,
            on: json!({"gate": {"on": null}, "text": "s"}),
            off: json!({"gate": {"on": null}, "text": "a"}),
        },
        GuardCase {
            guard: Guard::Widened,
            condition: r#"not (and $.Values.gate (hasPrefix "0" (sha256sum $.Values.text)))"#,
            on: json!({"text": "a"}),
            off: json!({"text": "s"}),
        },
    ]
}

/// The same guards on a loop, reading the chart's values, and on the member the loop visits.
fn guarded_charts() -> Vec<Chart> {
    guard_cases()
        .iter()
        .flat_map(|case| [guarded_chart(case, true), guarded_chart(case, false)])
        .collect()
}

/// `facts` as a member states them: null deletes a default, and a member has none to delete.
fn member_facts(facts: &Value) -> Value {
    match facts {
        Value::Object(entries) => entries
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), member_facts(value)))
            .collect(),
        other => other.clone(),
    }
}

fn guarded_chart(case: &GuardCase, outer: bool) -> Chart {
    let GuardCase {
        guard,
        condition,
        on,
        off,
    } = case;
    let bad = json!({"bad": [1]});
    let facts = json!({"gate": {"on": true}, "text": "a"});
    let mut documents = vec![json!({})];
    if outer {
        // A loop that never runs takes any value, and a running one only what it can iterate.
        for change in [on, off] {
            documents.extend(
                [json!(false), json!(""), json!(["a"])]
                    .map(|listed| with(change, &json!({ "listed": listed }))),
            );
        }
    }
    for (key, _) in FAILURES {
        for (change, opposite) in [(on, off), (off, on)] {
            if outer {
                documents.extend(
                    collections(&bad).map(|members| with(change, &json!({ (key): members }))),
                );
            } else {
                let member = with(&with(&facts, &member_facts(change)), &bad);
                documents.extend(collections(&member).map(|members| json!({ (key): members })));
                // The guard of one member says nothing about the failure of the next.
                let neighbour = with(&facts, &member_facts(opposite));
                documents.push(json!({ (key): [member, neighbour] }));
                documents.push(json!({ (key): {"first": neighbour, "second": member} }));
            }
        }
    }
    let (place, condition) = if outer {
        ("outer", (*condition).to_owned())
    } else {
        ("member", condition.replace("$.Values.", "."))
    };
    let loops = json!({"failed": [], "compared": [], "called": [], "listed": []});
    let mut template = guarded_loops(&condition) + CONFIG_MAP;
    if outer {
        template += &printed_list(&condition);
    }
    Chart {
        name: format!("{place} guard {condition}"),
        files: vec![
            ("Chart.yaml", PARENT.to_owned()),
            ("values.yaml", with(&facts, &loops).to_string()),
            ("templates/x.yaml", template),
        ],
        guard: *guard,
        documents,
    }
}

/// A dependency's failures happen only while its condition and tags enable it.
fn dependency_charts() -> Vec<Chart> {
    let template = guarded_loops("true") + CONFIG_MAP;
    [
        (
            "condition: kid.enabled",
            json!({"enabled": false}),
            json!({}),
        ),
        (
            "tags: [extra]",
            json!({}),
            json!({"tags": {"extra": false}}),
        ),
    ]
    .into_iter()
    .map(|(activation, off_in_child, off)| {
        let mut documents = Vec::new();
        for (key, _) in FAILURES {
            for member in [json!({"bad": [1]}), json!({"bad": null})] {
                for members in collections(&member) {
                    let kid = json!({ (key): members });
                    documents.extend([
                        json!({ "kid": kid }),
                        with(&off, &json!({"kid": with(&off_in_child, &kid)})),
                    ]);
                }
            }
        }
        Chart {
            name: format!("dependency {activation}"),
            files: vec![
                (
                    "Chart.yaml",
                    format!(
                        "{{apiVersion: v2, name: law, version: 1.0.0, dependencies: [{{name: kid, version: 1.0.0, {activation}}}]}}\n"
                    ),
                ),
                ("values.yaml", "{}\n".to_owned()),
                ("templates/x.yaml", CONFIG_MAP.to_owned()),
                (
                    "charts/kid/Chart.yaml",
                    "{apiVersion: v2, name: kid, version: 1.0.0}\n".to_owned(),
                ),
                (
                    "charts/kid/values.yaml",
                    "{failed: [], compared: [], called: []}\n".to_owned(),
                ),
                ("charts/kid/templates/x.yaml", template.clone()),
            ],
            guard: Guard::Exact,
            documents,
        }
    })
    .collect()
}

/// A constraint behind a guard refuses only values on which the guard holds, and all of them where a
/// condition can state the guard exactly.
#[test]
fn constraints_hold_only_where_their_guards_do() -> eyre::Result<()> {
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let kubernetes = OfflineKubernetesValidator::with_crd_catalog(
        &bundle.join("kubernetes-json-schema-cache"),
        &bundle.join("crds-catalog-cache"),
        KUBERNETES_RELEASE,
    )?;
    let mut disagreements = Vec::new();
    for chart in gated_charts()
        .into_iter()
        .chain(guarded_charts())
        .chain(dependency_charts())
    {
        judge(&chart, &bundle, &kubernetes, &mut disagreements)
            .wrap_err_with(|| chart.name.clone())?;
    }
    eyre::ensure!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    Ok(())
}

/// Pieces of text the YAML scanner treats specially, and ordinary ones around them.
const TEXTS: [&str; 40] = [
    "a",
    "b_c",
    "1",
    "08",
    "0x1",
    "1.",
    "1.5",
    "1e3",
    "true",
    "No",
    "null",
    "~",
    ".inf",
    " ",
    "\t",
    "#",
    ":",
    "-",
    "?",
    "&a",
    "*a",
    "!",
    "!!str",
    "!!int",
    "|",
    ">",
    "\"",
    "'",
    "{",
    "}",
    "[",
    ",",
    "%",
    "@",
    "`",
    "=",
    "+",
    "/",
    "\\",
    "<no value>",
];

/// The document Helm decodes `slot: <text>` into, for each text.
fn decoded_by_helm(texts: &[String]) -> eyre::Result<Vec<Value>> {
    let chart = test_util::scratch::ScratchDir::new("plain-scalar-reader")?;
    write_chart(
        chart.path(),
        &[
            ("Chart.yaml", PARENT),
            ("values.yaml", "texts: []\n"),
            (
                "templates/x.yaml",
                indoc! {r#"
                    {{- $decoded := list }}
                    {{- range .Values.texts }}
                    {{- $text := replace "<no value>" "" . }}
                    {{- $decoded = append $decoded (fromYaml (printf "slot: %s" $text)) }}
                    {{- end }}
                    # {{ $decoded | toJson }}
                "#},
            ),
        ],
    )?;
    let probe = PinnedHelmChart::prepare(HelmRunner::shared()?, chart.path())?
        .adjudicate(&json!({ "texts": texts }))?;
    let rendered = String::from_utf8(probe.rendered.stdout)?;
    let decoded: Vec<Value> = serde_json::from_str(
        rendered
            .lines()
            .filter_map(|line| line.strip_prefix("# "))
            .find(|line| line.starts_with('['))
            .ok_or_eyre("no decoded texts")?,
    )?;
    sim_assert_eq!(have: decoded.len(), want: texts.len());
    Ok(decoded)
}

/// A chart that writes one value each into a string, a boolean and an integer slot.
fn plain_slot_schema() -> eyre::Result<jsonschema::Validator> {
    let chart = test_util::scratch::ScratchDir::new("plain-scalar-slots")?;
    write_chart(
        chart.path(),
        &[
            ("Chart.yaml", PARENT),
            (
                "values.yaml",
                "{string: a, boolean: 'true', integer: '1'}\n",
            ),
            (
                "templates/x.yaml",
                indoc! {"
                    apiVersion: v1
                    kind: ConfigMap
                    metadata:
                      name: x
                    data:
                      slot: {{ .Values.string }}
                    ---
                    apiVersion: v1
                    kind: Pod
                    metadata:
                      name: x
                    spec:
                      hostNetwork: {{ .Values.boolean }}
                      priority: {{ .Values.integer }}
                      containers:
                      - name: a
                        image: nginx
                "},
            ),
        ],
    )?;
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    Ok(jsonschema::validator_for(&generate(
        chart.path(),
        &bundle,
    )?)?)
}

/// Kubernetes takes null for every optional field, and no integer beyond 64 bits.
fn fits(slot: &str, scalar: &Value) -> bool {
    match slot {
        "string" => scalar.is_string() || scalar.is_null(),
        "boolean" => scalar.is_boolean() || scalar.is_null(),
        _ => scalar.as_f64().map_or(scalar.is_null(), |number| {
            number.fract() == 0.0 && number.abs() < 1e18
        }),
    }
}

/// Helm renders a value's text into the manifest and then decodes the manifest, so a plain slot
/// accepts every text whose decoded scalar fits it.
#[test]
fn plain_slots_accept_every_text_that_decodes_into_them() -> eyre::Result<()> {
    let texts = std::iter::once(String::new())
        .chain(TEXTS.iter().map(|text| (*text).to_owned()))
        .chain(
            TEXTS
                .iter()
                .flat_map(|left| TEXTS.iter().map(move |right| format!("{left}{right}"))),
        )
        .collect::<Vec<_>>();
    let documents = decoded_by_helm(&texts)?;
    let schema = plain_slot_schema()?;
    let mut refused = Vec::new();
    for slot in ["string", "boolean", "integer"] {
        let mut fitting = 0;
        for (text, document) in texts.iter().zip(&documents) {
            // More keys mean that the text ended the scalar and wrote on.
            let Some(scalar) = document
                .as_object()
                .filter(|document| document.len() == 1)
                .and_then(|document| document.get("slot"))
                .filter(|scalar| fits(slot, scalar))
            else {
                continue;
            };
            fitting += 1;
            let defaults = json!({"string": "a", "boolean": "true", "integer": "1"});
            if !schema.is_valid(&with(&defaults, &json!({ (slot): text }))) {
                refused.push(format!("{slot}: {text:?} decodes to {scalar}"));
            }
        }
        eyre::ensure!(fitting > 1, "no text fits the {slot} slot");
    }
    eyre::ensure!(refused.is_empty(), "{}", refused.join("\n"));
    Ok(())
}

fn write_chart(directory: &Path, files: &[(&str, &str)]) -> eyre::Result<()> {
    for (path, contents) in files {
        let path = directory.join(path);
        fs::create_dir_all(path.parent().ok_or_eyre("a chart file has a folder")?)?;
        fs::write(path, contents)?;
    }
    Ok(())
}

fn judge(
    chart: &Chart,
    bundle: &Path,
    kubernetes: &OfflineKubernetesValidator,
    disagreements: &mut Vec<String>,
) -> eyre::Result<()> {
    let Chart {
        name,
        files,
        guard,
        documents,
    } = chart;
    let runner = HelmRunner::shared()?;
    let directory = test_util::scratch::ScratchDir::new("guarded-failures")?;
    let files = files
        .iter()
        .map(|(path, contents)| (*path, contents.as_str()))
        .collect::<Vec<_>>();
    write_chart(directory.path(), &files)?;
    let helm = PinnedHelmChart::prepare(runner, directory.path())?;
    let schema = jsonschema::validator_for(&generate(directory.path(), bundle)?)?;
    let (mut accepted, mut refused) = (0, 0);
    for document in documents {
        let probe = helm.adjudicate(document)?;
        let valid = probe.rendered.success()
            && match kubernetes.validate(runner, &probe.rendered.stdout)? {
                KubernetesVerdict::Valid => true,
                KubernetesVerdict::Invalid(_) => false,
                KubernetesVerdict::Uncertain(reasons) => {
                    eyre::bail!("{document}: undecided: {reasons:?}")
                }
            };
        accepted += usize::from(valid);
        refused += usize::from(!valid);
        let values = probe
            .values
            .ok_or_eyre("Helm could not coalesce the values")?;
        let allowed = schema.is_valid(values.as_json());
        if valid && !allowed {
            disagreements.push(format!("{name}: refuses {document}"));
        }
        if !valid && allowed && *guard == Guard::Exact {
            disagreements.push(format!("{name}: accepts {document}"));
        }
    }
    eyre::ensure!(accepted > 0, "{name}: Helm accepts no document");
    eyre::ensure!(
        (refused > 0) == (*guard != Guard::Offline),
        "{name}: Helm refuses {refused} documents, so the guard is not the one it claims to be"
    );
    Ok(())
}

fn generate(chart: &Path, bundle: &Path) -> eyre::Result<Value> {
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: VfsPath::new(PhysicalFS::new(chart)).into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            // A default's type is policy, not Helm's verdict (ADR 0043).
            declared_types: DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec![KUBERNETES_RELEASE.to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    Ok(session.into_generated_schema()?.schema)
}
