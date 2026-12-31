//! Laws whose judge is pinned Helm itself: every expectation is computed, none is written down.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes};
use helm_schema_test_support::helm::adjudication::{KUBERNETES_RELEASE, PinnedHelmChart};
use helm_schema_test_support::helm::invocation::HelmRunner;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use judged_chart::{Kubernetes, Verdicts};

#[path = "common/judged_chart.rs"]
mod judged_chart;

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
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let mut disagreements = Vec::new();
    for chart in gated_charts()
        .into_iter()
        .chain(guarded_charts())
        .chain(dependency_charts())
    {
        judge(&chart, kubernetes, &mut disagreements).wrap_err_with(|| chart.name.clone())?;
    }
    eyre::ensure!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    Ok(())
}

/// A linear congruential generator, so that every run tests the same charts.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(self.0 >> 33).unwrap_or_default() % bound
    }

    fn pick<T: Copy + Default>(&mut self, items: &[T]) -> T {
        items
            .get(self.below(items.len()))
            .copied()
            .unwrap_or_default()
    }
}

/// What stands before the entries, their column, how one begins, and what stands behind them.
const LINE_BREAK_PLACES: &[(&str, &str, &str, &str)] = &[
    (
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata: {name: x}
            data:
        "},
        "  ",
        "key: ",
        "immutable: {{ .Values.typed }}\n",
    ),
    (
        indoc! {"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
              annotations:
        "},
        "    ",
        "key: ",
        indoc! {"
            spec:
              hostNetwork: {{ .Values.typed }}
              containers: [{name: c, image: i}]
        "},
    ),
    (
        indoc! {"
            apiVersion: v1
            kind: Pod
            metadata: {name: x}
            spec:
              containers:
                - name: c
                  image: i
                  args:
        "},
        "        ",
        "- ",
        "      tty: {{ .Values.typed }}\n",
    ),
];

/// A manifest with choices that begin and end around the last line breaks before a typed field, and
/// how many they are. A line that loses its break makes that field a part of a block scalar, of a
/// comment or of another value.
fn choices_around_line_breaks(random: &mut Random) -> (String, usize) {
    let (before, column, entry, after) = random.pick(LINE_BREAK_PLACES);
    let mut text = before.to_owned();
    for index in 0..=random.below(3) {
        text.push_str(column);
        text.push_str(&entry.replace("key", &format!("key{index}")));
        if random.below(5) < 3 {
            text.push_str(random.pick(&["|", "|-", "|+", ">"]));
            text.push('\n');
            for _ in 0..=random.below(3) {
                text.push_str(column);
                text.push_str("  ");
                text.push_str(random.pick(&["x", "y: 1", "# z", "- w", "a b"]));
                text.push_str(random.pick(&["\n", " # c\n"]));
            }
        } else {
            text.push_str(random.pick(&["v\n", "\"1\"\n", "v # c\n"]));
        }
        if random.below(3) == 0 {
            text.push('\n');
        }
    }
    let entries = text.get(before.len()..).unwrap_or_default();
    let mut places = BTreeSet::new();
    for (at, _) in entries.rmatch_indices('\n').take(6) {
        let at = before.len() + at;
        // Before and behind the line break, and behind the indentation of the next line.
        places.extend([at, at + 1, at + 3 + column.len()]);
    }
    for (at, _) in entries.match_indices(" #") {
        places.insert(before.len() + at);
    }
    let places: Vec<usize> = places.into_iter().filter(|&at| at <= text.len()).collect();
    text.push_str(after);

    let mut choices: Vec<Range<usize>> = Vec::new();
    for _ in 0..random.below(3) + 2 {
        let start = match choices.last() {
            // Where one choice ends, the next one often begins.
            Some(last) if random.below(5) < 3 => last.end,
            _ => random.pick(&places),
        };
        let behind = places.partition_point(|&at| at <= start);
        let Some(&end) = places.get(behind + random.below(6)) else {
            continue;
        };
        let nests = |other: &Range<usize>| {
            end <= other.start
                || other.end <= start
                || start <= other.start && other.end <= end
                || other.start <= start && end <= other.end
        };
        if !choices.contains(&(start..end)) && choices.iter().all(nests) {
            choices.push(start..end);
        }
    }
    choices.sort_by_key(|choice| (choice.start, Reverse(choice.end)));
    let endings: Vec<String> = choices
        .iter()
        .map(|_| match random.below(15) {
            0 => "{{ else }}other{{ end }}".to_owned(),
            1 => indoc! {"
                {{ else }}other
                {{ end }}"}
            .to_owned(),
            2 => format!("{{{{ else }}}}\n{column}  other{{{{ end }}}}"),
            _ => "{{ end }}".to_owned(),
        })
        .collect();
    (printed_by_choices(&text, &choices, &endings), choices.len())
}

/// The template that prints `text`, each part of it only where its choice is taken.
fn printed_by_choices(text: &str, choices: &[Range<usize>], endings: &[String]) -> String {
    let mut template = String::new();
    for at in 0..=text.len() {
        for (_, ending) in choices
            .iter()
            .zip(endings)
            .rev()
            .filter(|(choice, _)| choice.end == at)
        {
            template.push_str(ending);
        }
        for (index, _) in choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| choice.start == at)
        {
            template.extend(["{{ if .Values.choice", &index.to_string(), " }}"]);
        }
        template.push_str(text.get(at..at + 1).unwrap_or_default());
    }
    template
}

/// Generates the schema of a chart and shows Helm every document it refuses. Returns the documents
/// that Helm takes nevertheless, over `-f` or `--set`, and counts the refused ones.
fn refused_though_helm_accepts(
    template: &str,
    defaults: &Value,
    documents: impl IntoIterator<Item = Value>,
    refused: &mut usize,
) -> eyre::Result<Vec<String>> {
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let runner = HelmRunner::shared()?;
    let directory = test_util::scratch::ScratchDir::new("random-chart")?;
    write_chart(
        directory.path(),
        &[
            ("Chart.yaml", PARENT),
            ("values.yaml", &defaults.to_string()),
            ("templates/manifest.yaml", template),
        ],
    )?;
    let schema = kubernetes.generated_schema(directory.path(), recovered_only(), true)?;
    let chart = PinnedHelmChart::prepare(runner, directory.path())?;
    let mut disagreements = Vec::new();
    for document in documents {
        if schema.is_valid(&with(defaults, &document)) {
            continue;
        }
        *refused += 1;
        if kubernetes
            .judge_overlay(runner, &chart, &document, &schema, false)?
            .helm
        {
            disagreements.push(format!("refuses {document} of\n{template}"));
        }
    }
    Ok(disagreements)
}

/// Every combination of the choices keeps the document of the file apart from the others, whichever
/// certificate of the layout allows which choice to be missing.
#[test]
fn choices_around_line_breaks_refuse_nothing_helm_accepts() -> eyre::Result<()> {
    const CHARTS: usize = 150;
    let mut random = Random(0x5eed_11fe_b4ea_0001);
    let mut refused = 0_usize;
    let mut disagreements = Vec::new();
    for _ in 0..CHARTS {
        let (template, choices) = choices_around_line_breaks(&mut random);
        let document = |chosen: usize, typed: Value| {
            (0..choices)
                .map(|index| (format!("choice{index}"), json!(chosen & (1 << index) != 0)))
                .chain([("typed".to_owned(), typed)])
                .collect::<Value>()
        };
        let documents = (0..1 << choices)
            .flat_map(|chosen| [json!("text"), json!(true)].map(|typed| document(chosen, typed)));
        disagreements.extend(refused_though_helm_accepts(
            &template,
            &document(usize::MAX, json!(false)),
            documents,
            &mut refused,
        )?);
    }
    eyre::ensure!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    eyre::ensure!(
        refused >= 300,
        "the schemas refuse only {refused} documents"
    );
    Ok(())
}

/// A chart may ship a version that the target release does not serve. There is no schema for it,
/// and nobody can install its defaults there, but the schema claims nothing.
#[test]
fn a_default_version_without_a_schema_claims_nothing() -> eyre::Result<()> {
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    for (shipped, is_known) in [("batch/v1", true), ("batch/v1beta1", false)] {
        let chart = test_util::scratch::ScratchDir::new("shipped-version")?;
        write_chart(
            chart.path(),
            &[
                ("Chart.yaml", PARENT),
                (
                    "values.yaml",
                    &format!("{{version: {shipped}, suspend: false}}\n"),
                ),
                (
                    "templates/x.yaml",
                    indoc! {"
                        apiVersion: {{ .Values.version }}
                        kind: CronJob
                        metadata:
                          name: x
                        spec:
                          suspend: {{ .Values.suspend }}
                          schedule: '0 0 * * *'
                          jobTemplate:
                            spec:
                              template:
                                spec:
                                  restartPolicy: Never
                                  containers:
                                  - name: x
                                    image: nginx
                    "},
                ),
            ],
        )?;
        let schema = kubernetes.generated_schema(chart.path(), recovered_only(), true)?;
        for (version, suspend, is_allowed) in [
            (shipped, json!(false), true),
            (shipped, json!("never"), !is_known),
            ("batch/v2", json!("never"), true),
        ] {
            sim_assert_eq!(
                have: schema.is_valid(&json!({"version": version, "suspend": suspend})),
                want: is_allowed,
                "{shipped}: {version} {suspend}"
            );
        }
    }
    Ok(())
}

/// Without a cluster Helm answers `.Capabilities.APIVersions.Has` from its own client. The table
/// holds the stable versions of it.
#[test]
fn known_api_versions_are_the_pinned_helms() -> eyre::Result<()> {
    let chart = test_util::scratch::ScratchDir::new("api-versions")?;
    write_chart(
        chart.path(),
        &[
            ("Chart.yaml", PARENT),
            ("values.yaml", "{}\n"),
            (
                "templates/x.yaml",
                "# {{ .Capabilities.APIVersions | toJson }}\n",
            ),
        ],
    )?;
    let probe =
        PinnedHelmChart::prepare(HelmRunner::shared()?, chart.path())?.adjudicate(&json!({}))?;
    let rendered = String::from_utf8(probe.rendered.stdout)?;
    let mut helm: Vec<String> = serde_json::from_str(
        rendered
            .lines()
            .filter_map(|line| line.strip_prefix("# "))
            .find(|line| line.starts_with('['))
            .ok_or_eyre("no API versions")?,
    )?;
    helm.retain(|api| !api.contains("alpha") && !api.contains("beta"));
    helm.sort_unstable();
    sim_assert_eq!(have: helm_schema_core::HELM_STABLE_API_VERSIONS.to_vec(), want: helm);
    Ok(())
}

/// A stable version that the release serves is always there, so its branch is checked and the
/// other one never runs. No version is certainly missing (`--api-versions` adds it) and no other
/// one is certainly there, so neither branch claims anything.
#[test]
fn only_a_stable_served_version_decides_a_branch() -> eyre::Result<()> {
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    for (api, is_certain) in [
        ("v1", true),
        ("policy/v1", true),
        // Served and known to Helm, but a beta.
        ("flowcontrol.apiserver.k8s.io/v1beta3", false),
        // Known to Helm alone: removed from the release, or not yet in it.
        ("policy/v1beta1", false),
        ("resource.k8s.io/v1", false),
        // Known to neither.
        ("autoscaling/v2beta2", false),
        // Known to the cluster alone.
        ("policy/v1/PodDisruptionBudget", false),
        ("monitoring.coreos.com/v1", false),
    ] {
        let chart = test_util::scratch::ScratchDir::new("api-version-branches")?;
        let template = formatdoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              {{{{- if .Capabilities.APIVersions.Has "{api}" }}}}
              served: {{{{ required "served" .Values.served | quote }}}}
              {{{{- else }}}}
              missing: {{{{ required "missing" .Values.missing | quote }}}}
              {{{{- end }}}}
        "#};
        write_chart(
            chart.path(),
            &[
                ("Chart.yaml", PARENT),
                ("values.yaml", "{served: a, missing: a}\n"),
                ("templates/x.yaml", &template),
            ],
        )?;
        let schema = kubernetes.generated_schema(chart.path(), recovered_only(), true)?;
        for (values, is_allowed) in [
            (json!({"served": "a", "missing": ""}), true),
            (json!({"served": "", "missing": "a"}), !is_certain),
        ] {
            sim_assert_eq!(have: schema.is_valid(&values), want: is_allowed, "{api}: {values}");
        }
    }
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
fn plain_slot_schema() -> eyre::Result<judged_chart::GeneratedSchema> {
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
    Kubernetes::shared(KUBERNETES_RELEASE)?.generated_schema(chart.path(), recovered_only(), true)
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

/// Edits of a text. Some add characters of their own.
const EDITS: [&str; 15] = [
    "trim",
    "trunc 3",
    "trunc -3",
    r#"trimSuffix ":""#,
    r#"trimPrefix "a""#,
    r#"trimAll "-""#,
    "base",
    "dir",
    "b64enc",
    r#"trunc 63 | trimSuffix "-""#,
    r#"trim | replace "a" "\n""#,
    r#"trim | replace "a" " " | trunc 5"#,
    r#"replace "a " "\"" | trim"#,
    r#"replace "ab" "- ""#,
    r#"regexReplaceAll "[ab]" "TEXT" "\n""#,
];

/// Places of an edited text, each with lines behind it. The last two may have a deeper line, which
/// becomes the value of a key that the text ends with or leaves empty.
const PLACES: [&str; 5] = [
    "      pair: TEXT\n",
    "      pair: ab:TEXT\n",
    indoc! {"
        \x20     list:
              - TEXT
              - last
    "},
    indoc! {"
        \x20     pair: TEXT
              {{- with .Values.deeper }}
                {{- toYaml . | nindent 8 }}
              {{- end }}
    "},
    indoc! {"
        \x20     - TEXT
              {{- with .Values.deeper }}
                {{- toYaml . | nindent 8 }}
              {{- end }}
    "},
];

/// Places beside Helm's document separator, with another document behind it. At the start of a line
/// the text itself can be the separator.
const SEPARATED_PLACES: [&str; 2] = [
    indoc! {"
          pair: TEXT
    ---
    NEXT"},
    indoc! {"
          pair: a
    TEXT
    NEXT"},
];

/// A free field that prints an edited text of two values, with typed fields behind it.
fn edited_text_charts(place: &str, edits: &[&str], documents: &[Value]) -> Vec<Chart> {
    let next = indoc! {"
        apiVersion: traefik.io/v1alpha1
        kind: Middleware
        metadata:
          name: z
        spec:
    "};
    let mut charts = Vec::new();
    for &edit in edits {
        for text in [
            r#"(printf "%s%s" .Values.left .Values.right)"#,
            r#"(include "lines" .)"#,
        ] {
            // Only `trim` takes the line breaks around a helper's text away.
            let is_helper = text.contains("include");
            if is_helper && !edit.starts_with("trim |") && edit != "trim" {
                continue;
            }
            let printed = edit
                .strip_prefix(r#"regexReplaceAll "[ab]" "TEXT" "#)
                .map_or_else(
                    || format!("{{{{ {text} | {edit} }}}}"),
                    |added| format!(r#"{{{{ regexReplaceAll "[ab]" {text} {added} }}}}"#),
                );
            let template = [
                indoc! {r#"
                        {{- define "lines" }}
                        {{ .Values.left }}{{ .Values.right }}
                        {{ end -}}
                        apiVersion: traefik.io/v1alpha1
                        kind: Middleware
                        metadata:
                          name: x
                        spec:
                          plugin:
                            free:
                    "#},
                &place.replace("TEXT", &printed).replace("NEXT", next),
                indoc! {"
                    \x20 retry:
                        attempts: {{ .Values.attempts }}
                "},
                indoc! {"
                    \x20 addPrefix:
                        prefix: {{ .Values.close }}
                "},
            ]
            .concat();
            charts.push(Chart {
                name: format!("{edit} of {text} in {place:?}"),
                files: vec![
                    ("Chart.yaml", PARENT.to_owned()),
                    (
                        "values.yaml",
                        json!({"left": "a", "right": "", "attempts": 3, "close": "ok"}).to_string(),
                    ),
                    ("templates/x.yaml", template),
                ],
                guard: Guard::Widened,
                documents: documents.to_vec(),
            });
        }
    }
    charts
}

/// Texts that YAML reads as something else than a word, or that go beyond their line.
const ODD_TEXTS: &[&str] = &[
    "",
    "a",
    "a:",
    "a: ",
    "a: b",
    "- ",
    "- a",
    "?",
    "? ",
    "? a",
    ": a",
    "a #b",
    "&a",
    "*a",
    "!!binary",
    "!!map",
    "\"a",
    "'a",
    "[a",
    "{a",
    "- \"a",
    "a: 'b",
    "|",
    ">-",
    indoc! {"
        a
        b"},
    concat!('\n', "a"),
    "a\n",
    " a",
    "<no value>\"a",
    "%a",
    "@a",
    "---",
    "~",
    "\ta",
];

/// Ordinary texts in pairs, each with a right and then a wrong value for the field behind them.
fn ordinary_documents() -> Vec<Value> {
    let texts = ["a", "b/c:d", "x-1.2", "", "1", "b c", "a:b", "-", "#x"];
    texts
        .iter()
        .flat_map(|left| texts.iter().map(move |right| (left, right)))
        .flat_map(|(left, right)| {
            [json!(3), json!("no")]
                .map(|attempts| json!({"left": left, "right": right, "attempts": attempts}))
        })
        .collect()
}

/// The odd texts with a wrong value behind them, each beside every one of `others`.
fn odd_documents(others: &[Value]) -> Vec<Value> {
    let mut documents = vec![
        json!({}),
        json!({"attempts": "no"}),
        json!({"left": "x-1.2", "right": "", "close": "ok", "attempts": 3}),
        json!({"left": "---", "right": "", "close": "ok", "attempts": 3}),
    ];
    for left in ODD_TEXTS {
        // What ends the quote that the text opens, two fields later.
        let close = left.matches(['"', '\'']).next().unwrap_or("ok");
        for right in ["", ":", concat!('\n', "  a: ")] {
            let document = json!({
                "left": left, "right": right, "close": close, "attempts": "no",
            });
            documents.extend(others.iter().map(|other| with(&document, other)));
        }
    }
    documents
}

/// Counts the pairs of [`ordinary_documents`] that Helm and Kubernetes tell apart, and records where
/// the schema does not.
fn judge_mistakes(
    chart: &Chart,
    ordinary: &[Value],
    disagreements: &mut Vec<String>,
) -> eyre::Result<usize> {
    let verdicts = file_verdicts(chart).wrap_err_with(|| chart.name.clone())?;
    let mut mistakes = 0;
    for (documents, verdicts) in ordinary.chunks(2).zip(verdicts.chunks(2)) {
        let ([right, wrong], [with_right, with_wrong]) = (documents, verdicts) else {
            continue;
        };
        if !with_right.helm || with_wrong.helm {
            continue;
        }
        mistakes += 1;
        if !with_right.schema {
            disagreements.push(format!("{}: refuses {right}", chart.name));
        }
        if with_wrong.schema {
            disagreements.push(format!("{}: accepts {wrong}", chart.name));
        }
    }
    Ok(mistakes)
}

/// An edited text that stays on its line leaves the lines behind it in their places, so a mistake
/// there is refused. A text that takes them in, or that a deeper line completes, refuses nothing.
#[test]
fn an_edited_text_keeps_the_lines_behind_it() -> eyre::Result<()> {
    let ordinary = ordinary_documents();
    // Edits that write a quote or a line break promise nothing about an ordinary text.
    let harmless = EDITS
        .into_iter()
        .filter(|edit| !edit.contains('\\'))
        .collect::<Vec<_>>();

    let mut disagreements = Vec::new();
    for place in PLACES.into_iter().chain(SEPARATED_PLACES) {
        let has_deeper = place.contains("deeper");
        let is_separated = SEPARATED_PLACES.contains(&place);
        let edits = |edits: &[&'static str]| {
            let edits = edits.iter().copied();
            edits
                .filter(|edit| !is_separated || edit.starts_with("tr"))
                .collect::<Vec<_>>()
        };
        let documents = if has_deeper {
            odd_documents(&[json!({}), json!({"deeper": {"b": 1}})])
        } else {
            odd_documents(&[json!({})])
        };
        for chart in edited_text_charts(place, &edits(&EDITS), &documents) {
            let verdicts = file_verdicts(&chart).wrap_err_with(|| chart.name.clone())?;
            let (mut accepted, mut refused) = (0, 0);
            for (document, Verdicts { helm, schema }) in documents.iter().zip(verdicts) {
                accepted += usize::from(helm);
                refused += usize::from(!helm);
                if helm && !schema {
                    disagreements.push(format!("{}: refuses {document}", chart.name));
                }
            }
            eyre::ensure!(
                accepted > 0 && refused > 0,
                "{}: {accepted} accepted, {refused} refused",
                chart.name
            );
        }
        if has_deeper || place.contains(concat!('\n', "TEXT")) {
            continue;
        }
        // A replacement behind `trim` may turn a letter into a blank that `trim` never saw, so a
        // helper's text with breaks around it promises nothing there.
        let kept =
            |chart: &Chart| !(chart.name.contains("include") && chart.name.contains("replace"));
        let charts = edited_text_charts(place, &edits(&harmless), &ordinary);
        for chart in charts.into_iter().filter(kept) {
            let mistakes = judge_mistakes(&chart, &ordinary, &mut disagreements)?;
            eyre::ensure!(mistakes > 9, "{}: {mistakes} mistakes", chart.name);
        }
    }
    eyre::ensure!(
        disagreements.is_empty(),
        "{} disagreements:\n{}",
        disagreements.len(),
        disagreements.join("\n")
    );
    Ok(())
}

/// What a helper prints on each of two lines, with what stands behind the helper.
const LINES: [&str; 5] = [
    "{{ .Values.VALUE }}",
    "{{ .Values.VALUE | b64enc }}",
    "{{ .Values.VALUE | quote }}",
    "{{ .Values.VALUE | toYaml }}",
    "{{ .Values.VALUE | toString | sha256sum }}",
];

/// `trim` takes the breaks at the ends of a helper's text away, and the ones inside stay. A null is
/// no end: `trim` still sees its `<no value>`, which Helm takes out last. Here a line `spec:` of the
/// helper takes the field behind it out of the metadata.
#[test]
fn a_trimmed_helper_keeps_the_breaks_between_its_lines() -> eyre::Result<()> {
    let values = [
        json!(null),
        json!(""),
        json!("a"),
        json!("spec:"),
        json!(1),
        json!(true),
        json!([]),
        json!(["a"]),
        json!({}),
        json!({"spec": null}),
    ];
    let mut documents = Vec::new();
    for first in &values {
        for second in &values {
            for tail in ["", "spec:"] {
                documents
                    .push(json!({"first": first, "second": second, "tail": tail, "flag": true}));
            }
        }
    }
    let mut moved = 0;
    let mut disagreements = Vec::new();
    for first in LINES {
        for second in LINES {
            let lines = [
                first.replace("VALUE", "first"),
                second.replace("VALUE", "second"),
            ];
            let template = [
                "{{- define \"lines\" }}\n",
                &lines.join("\n"),
                concat!('\n', "{{- end }}", '\n'),
                indoc! {r#"
                    apiVersion: v1
                    kind: Service
                    metadata:
                      name: x
                      annotations:
                        note: {{ include "lines" . | trim }}{{ .Values.tail }}
                        publishNotReadyAddresses: {{ .Values.flag }}
                "#},
            ]
            .concat();
            let chart = Chart {
                name: lines.join(", "),
                files: vec![
                    ("Chart.yaml", PARENT.to_owned()),
                    (
                        "values.yaml",
                        json!({"first": "a", "second": "", "tail": "", "flag": "ok"}).to_string(),
                    ),
                    ("templates/x.yaml", template),
                ],
                guard: Guard::Widened,
                documents: documents.clone(),
            };
            let verdicts = file_verdicts(&chart).wrap_err_with(|| chart.name.clone())?;
            for (document, Verdicts { helm, schema }) in documents.iter().zip(verdicts) {
                moved += usize::from(helm);
                if helm && !schema {
                    disagreements.push(format!("{}: refuses {document}", chart.name));
                }
            }
        }
    }
    eyre::ensure!(moved > 0, "no line leaves the metadata");
    eyre::ensure!(
        disagreements.is_empty(),
        "{} disagreements:\n{}",
        disagreements.len(),
        disagreements.join("\n")
    );
    Ok(())
}

/// Both verdicts on each document of a chart, given as a values file only: `--set` reads texts and
/// small numbers alike.
fn file_verdicts(chart: &Chart) -> eyre::Result<Vec<Verdicts>> {
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let runner = HelmRunner::shared()?;
    let (helm, schema) = prepared(&chart.files, kubernetes)?;
    let version = helm
        .kubernetes_version()
        .ok_or_eyre("chart has no default Kubernetes version")?;
    chart
        .documents
        .iter()
        .map(|document| {
            let probe = helm.adjudicate(document)?;
            let (mut verdicts, lint) = kubernetes
                .judge(runner, &helm, version, probe, &schema)
                .wrap_err_with(|| document.to_string())?;
            verdicts.schema &= lint.is_none();
            Ok(verdicts)
        })
        .collect()
}

fn write_chart(directory: &Path, files: &[(&str, &str)]) -> eyre::Result<()> {
    for (path, contents) in files {
        let path = directory.join(path);
        fs::create_dir_all(path.parent().ok_or_eyre("a chart file has a folder")?)?;
        fs::write(path, contents)?;
    }
    Ok(())
}

/// A default's type is policy, not Helm's verdict (ADR 0043).
fn recovered_only() -> AuthoringPolicy {
    AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    }
}

/// A chart of these files, ready for Helm, and the schema generated for it.
fn prepared(
    files: &[(&str, String)],
    kubernetes: &Kubernetes,
) -> eyre::Result<(PinnedHelmChart, judged_chart::GeneratedSchema)> {
    let directory = test_util::scratch::ScratchDir::new("guarded-failures")?;
    let files = files
        .iter()
        .map(|(path, contents)| (*path, contents.as_str()))
        .collect::<Vec<_>>();
    write_chart(directory.path(), &files)?;
    let schema = kubernetes.generated_schema(directory.path(), recovered_only(), true)?;
    Ok((
        PinnedHelmChart::prepare(HelmRunner::shared()?, directory.path())?,
        schema,
    ))
}

fn judge(
    chart: &Chart,
    kubernetes: &Kubernetes,
    disagreements: &mut Vec<String>,
) -> eyre::Result<()> {
    let Chart {
        name,
        files,
        guard,
        documents,
    } = chart;
    let runner = HelmRunner::shared()?;
    let (chart, schema) = prepared(files, kubernetes)?;
    let (mut accepted, mut refused) = (0, 0);
    for document in documents {
        let lint_open = match name.as_str() {
            "full map gate" => [
                json!({"bad":true,"gate":{"on":null}}),
                json!({"gate":{"on":null},"port":"none"}),
                json!({"failed":[{"bad":[1]}],"gate":{"on":null}}),
                json!({"failed":{"only":{"bad":[1]}},"gate":{"on":null}}),
            ]
            .contains(document),
            "outer guard $.Values.gate" => [
                json!({"failed":[{"bad":[1]}],"gate":{"on":null}}),
                json!({"failed":{"only":{"bad":[1]}},"gate":{"on":null}}),
            ]
            .contains(document),
            "outer guard or $.Values.gate (hasPrefix \"0\" (sha256sum $.Values.text))" => [
                json!({"failed":[{"bad":[1]}],"gate":{"on":null},"text":"a"}),
                json!({"failed":{"only":{"bad":[1]}},"gate":{"on":null},"text":"a"}),
            ]
            .contains(document),
            _ => false,
        };
        let Verdicts {
            helm,
            schema: allowed,
        } = kubernetes
            .judge_overlay(runner, &chart, document, &schema, lint_open)
            .wrap_err_with(|| document.to_string())?;
        accepted += usize::from(helm);
        refused += usize::from(!helm);
        if helm && !allowed {
            disagreements.push(format!("{name}: refuses {document}"));
        }
        if !helm && allowed && *guard == Guard::Exact {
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
