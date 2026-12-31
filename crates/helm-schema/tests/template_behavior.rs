//! What small template shapes make of a values document.
//!
//! Each test names the documents that Helm renders into valid Kubernetes objects and those it does
//! not. Pinned Helm confirms every expectation in the same run across both value channels (`-f`
//! and `--set`, ADR 0044), and the generated schema must agree. A default's type is policy, not
//! Helm's verdict (ADR 0043), so schemas are generated with [`DeclaredTypes::Annotate`].

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes};
use helm_schema_test_support::helm::adjudication::{KUBERNETES_RELEASE, PinnedHelmChart};
use helm_schema_test_support::helm::invocation::HelmRunner;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

use judged_chart::{Kubernetes, Verdicts};

#[path = "common/judged_chart.rs"]
mod judged_chart;

/// Chart files by path.
type Files<'a> = Vec<(&'a str, String)>;

/// A chart named `demo` with one manifest and its helpers.
fn chart<'a>(values: &Value, helpers: &str, manifest: &str) -> Files<'a> {
    vec![
        (
            "Chart.yaml",
            "{apiVersion: v2, name: demo, version: 1.0.0}\n".to_owned(),
        ),
        ("values.yaml", values.to_string()),
        ("templates/_helpers.tpl", helpers.to_owned()),
        ("templates/manifest.yaml", manifest.to_owned()),
    ]
}

fn write(files: &[(&str, String)], directory: &Path) -> eyre::Result<()> {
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

/// Checks that Helm and the generated schema both accept exactly the documents marked `true`.
fn check(files: &[(&str, String)], documents: &[(Value, bool)]) -> eyre::Result<()> {
    let directory = ScratchDir::new("template-behavior")?;
    write(files, directory.path())?;
    check_chart(directory.path(), documents)
}

fn check_chart(chart: &Path, documents: &[(Value, bool)]) -> eyre::Result<()> {
    eyre::ensure!(
        documents.iter().any(|(_, accepted)| *accepted)
            && documents.iter().any(|(_, accepted)| !accepted),
        "only accepted and refused documents together can fail in both directions"
    );
    let runner = HelmRunner::shared()?;
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let helm = PinnedHelmChart::prepare(runner, chart)?;
    let schema = kubernetes.generated_schema(chart, recovered_only(), true)?;
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (document, accepted) in documents {
        let verdicts = kubernetes
            .judge_overlay(runner, &helm, document, &schema, false)
            .wrap_err_with(|| document.to_string())?;
        have.push((document.to_string(), verdicts));
        want.push((
            document.to_string(),
            Verdicts {
                helm: *accepted,
                schema: *accepted,
            },
        ));
    }
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

const CONFIG_MAP: &str = indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: x
"};

/// A Pod up to the fields of its only container.
const POD: &str = indoc! {"
    apiVersion: v1
    kind: Pod
    metadata:
      name: x
    spec:
      containers:
      - name: main
"};

/// A Service up to the items of its port list.
const SERVICE: &str = indoc! {"
    apiVersion: v1
    kind: Service
    metadata:
      name: x
    spec:
      ports:
"};

/// The capability half of the guard is a constant, so only the values half decides.
#[test]
fn a_constant_operand_keeps_the_values_half_of_a_guard() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            "",
            &formatdoc! {r#"
                {{{{- if and .Values.tolerations (semverCompare "^1.6-0" .Capabilities.KubeVersion.GitVersion) }}}}
                {POD}  tolerations:
                    {{{{- toYaml .Values.tolerations | nindent 4 }}}}
                {{{{- end }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"tolerations": []}), true),
            (json!({"tolerations": 0}), true),
            (json!({"tolerations": [{"key": "a"}]}), true),
            (json!({"tolerations": "a"}), false),
            (json!({"tolerations": [{"key": 7}]}), false),
        ],
    )
}

#[test]
fn a_file_run_through_tpl_reads_its_values() -> eyre::Result<()> {
    let mut files = chart(
        &json!({}),
        "",
        indoc! {r#"
            apiVersion: v1
            kind: Secret
            metadata:
              name: x
            data:
              clients.json: {{ tpl (.Files.Get "config/clients.json") . | b64enc }}
        "#},
    );
    files.push((
        "config/clients.json",
        indoc! {"
            {{- range $user := .Values.users }}
            {{ $user.username }}: {{ $user.password }}
            {{- end }}
        "}
        .to_owned(),
    ));
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"users": [{"username": "a", "password": "b"}]}), true),
            (json!({"users": {"a": {"username": "b"}}}), true),
            (json!({"users": ["a"]}), false),
            (json!({"users": "a"}), false),
        ],
    )
}

/// Helm registers every template file under its path, so an include of the path runs the file.
#[test]
fn an_included_template_file_reads_its_values() -> eyre::Result<()> {
    let mut files = chart(
        &json!({}),
        "",
        &formatdoc! {r#"
            {CONFIG_MAP}data:
              initialize: |-
                {{{{ include "demo/templates/_create.txt" . | nindent 4 }}}}
        "#},
    );
    files.push((
        "templates/_create.txt",
        indoc! {"
            {{- range $bucket := .Values.buckets }}
            create {{ $bucket.name }}
            {{- end }}
        "}
        .to_owned(),
    ));
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"buckets": [{"name": "a"}]}), true),
            (json!({"buckets": ["a"]}), false),
            (json!({"buckets": "a"}), false),
        ],
    )
}

/// `merge` keeps a destination value that is not empty and fills an empty one from the next source.
#[test]
fn merge_takes_the_first_value_that_is_not_empty() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"root": {"value": 30_000}, "fallback": {"value": 8080}}),
            "",
            &formatdoc! {r#"
                {{{{- $root := dict "root" .Values.root.value }}}}
                {{{{- $fallback := dict "fallback" .Values.fallback.value }}}}
                {{{{- $overrides := dict "fallback" 80 }}}}
                {{{{- $merged := merge $fallback $root $overrides }}}}
                {SERVICE}  - port: {{{{ $merged.fallback }}}}
                    nodePort: {{{{ $merged.root }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"fallback": {"value": 0}}), true),
            (json!({"fallback": {"value": ""}}), true),
            (json!({"fallback": {"value": null}}), true),
            (json!({"fallback": {"value": "a"}}), false),
            (json!({"root": {"value": null}}), true),
            (json!({"root": {"value": "a"}}), false),
            (json!({"root": "a"}), false),
            (json!({"fallback": "a"}), false),
            (json!({"root": null}), false),
            (json!({"fallback": null}), false),
        ],
    )?;
    check(
        &chart(
            &json!({"root": {"value": 1}, "override": 80}),
            "",
            &formatdoc! {r#"
                {{{{- $root := dict "root" .Values.root.value }}}}
                {{{{- $fallback := dict "fallback" "" }}}}
                {{{{- $overrides := dict "fallback" .Values.override }}}}
                {{{{- $merged := merge $fallback $root $overrides }}}}
                {SERVICE}  - port: {{{{ $merged.fallback }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"override": "a"}), false),
            (json!({"root": {"value": "a"}}), true),
            (json!({"root": "a"}), false),
            (json!({"root": null}), false),
        ],
    )
}

/// `printf "%q"` never prints an empty text, so its fallback is never used.
#[test]
fn a_quoted_primary_never_selects_its_fallback() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"alpha": "a", "beta": "b"}),
            "",
            &formatdoc! {r#"
                {CONFIG_MAP}data:
                  plain: {{{{ .Values.beta | default .Values.gamma }}}}
                  quoted: {{{{ printf "%q" .Values.alpha | default .Values.omega }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"omega": 7}), true),
            (json!({"alpha": "", "omega": 7}), true),
            (json!({"gamma": 7}), true),
            (json!({"beta": "", "gamma": 7}), false),
            (json!({"beta": "", "gamma": "c"}), true),
        ],
    )
}

#[test]
fn replaced_root_values_keep_the_types_of_their_fields() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"port": 80}),
            "",
            &formatdoc! {r#"
                {{{{- $_ := set . "Values" (.Values | toJson | fromJson) }}}}
                {SERVICE}  - port: {{{{ .Values.port }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"port": 90}), true),
            (json!({"port": "a"}), false),
        ],
    )
}

/// Velero prints the entries of a location's `config` below that key with `nindent`.
#[test]
fn entries_printed_with_nindent_stay_below_their_key() -> eyre::Result<()> {
    let location = |config: Value| json!({"locations": [{"config": config}]});
    check(
        &chart(
            &json!({}),
            "",
            indoc! {"
                apiVersion: velero.io/v1
                kind: BackupStorageLocation
                metadata:
                  name: x
                spec:
                {{- range .Values.locations }}
                  provider: aws
                  objectStorage:
                    bucket: b
                {{- with .config }}
                  config:
                {{- range $key, $value := . }}
                {{- $key | nindent 4 }}: {{ $value | quote }}
                {{- end }}
                {{- end }}
                {{- end }}
            "},
        ),
        &[
            (location(json!(null)), true),
            (location(json!({})), true),
            (location(json!({"region": "a"})), true),
            (location(json!({"region": 7})), true),
            (location(json!("a")), false),
            (json!({"locations": ["a"]}), false),
        ],
    )
}

/// Grafana runs every text of `grafana.ini` through `tpl`; the default text reads two other keys.
#[test]
fn a_default_program_in_a_loop_reads_the_values_it_names() -> eyre::Result<()> {
    let program = indoc! {"
        {{ if (and .Values.ingress.enabled .Values.ingress.hosts) }}{{ tpl (.Values.ingress.hosts | first) . }}
        {{- else if (and .Values.route.main.enabled .Values.route.main.hostnames) }}{{ tpl (.Values.route.main.hostnames | first) . }}
        {{- else }}fallback{{ end }}
    "};
    check(
        &chart(
            &json!({
                "ingress": {"enabled": false, "hosts": []},
                "route": {"main": {"enabled": false, "hostnames": []}},
                "grafana.ini": {"server": {"domain": program}},
            }),
            "",
            &formatdoc! {r#"
                {CONFIG_MAP}data:
                  grafana.ini: |
                    {{{{- range $section, $entries := index .Values "grafana.ini" }}}}
                    {{{{- if kindIs "map" $entries }}}}
                    {{{{- range $key, $value := $entries }}}}
                    {{{{- if kindIs "string" $value }}}}
                    {{{{ $key }}}} = {{{{ tpl $value $ }}}}
                    {{{{- else }}}}
                    {{{{ $key }}}} = {{{{ $value }}}}
                    {{{{- end }}}}
                    {{{{- end }}}}
                    {{{{- end }}}}
                    {{{{- end }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"ingress": null}), false),
            (json!({"route": null}), false),
            (json!({"route": {"main": null}}), false),
            (
                json!({"route": null, "ingress": {"enabled": true, "hosts": ["a"]}}),
                true,
            ),
            (
                json!({"ingress": null, "grafana.ini": {"server": {"domain": "a"}}}),
                true,
            ),
        ],
    )
}

#[test]
fn a_default_program_in_a_loop_runs_the_helper_it_includes() -> eyre::Result<()> {
    check(
        &chart(
            &json!({
                "bundles": [{"name": "a"}],
                "config": {"dag_processor": {"bundles": r#"{{ include "bundles" . }}"#}},
            }),
            r#"{{- define "bundles" -}}{{- range .Values.bundles -}}{{- .name -}}{{- end -}}{{- end -}}"#,
            &formatdoc! {"
                {CONFIG_MAP}data:
                  config: |
                    {{{{- $root := . }}}}
                    {{{{- range $section, $settings := .Values.config }}}}
                    {{{{- range $key, $value := $settings }}}}
                    {{{{ $key }}}} = {{{{ tpl ($value | toString) $root }}}}
                    {{{{- end }}}}
                    {{{{- end }}}}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"bundles": []}), true),
            (json!({"bundles": "a"}), false),
            (json!({"bundles": ["a"]}), false),
            (
                json!({"bundles": "a", "config": {"dag_processor": {"bundles": "b"}}}),
                true,
            ),
        ],
    )
}

#[test]
fn a_default_through_two_helpers_checks_only_a_name_that_is_set() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            indoc! {r#"
                {{- define "outer.fullname" -}}
                {{- include "inner.name" . -}}
                {{- end -}}
                {{- define "inner.name" -}}
                {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
                {{- end -}}
            "#},
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: {{ include "outer.fullname" . }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"nameOverride": "a"}), true),
            (json!({"nameOverride": ""}), true),
            (json!({"nameOverride": 0}), true),
            (json!({"nameOverride": []}), true),
            (json!({"nameOverride": 7}), false),
            (json!({"nameOverride": {"a": "b"}}), false),
            // The text reaches the manifest without quotes and is read as a number.
            (json!({"nameOverride": "7"}), false),
        ],
    )
}

/// A condition the interpreter gives up on widens to unknown instead of collapsing to `false` or
/// refusing renderable inputs. The short guard shows that the same program does refuse while the
/// condition is known.
#[test]
fn a_guard_beyond_the_operand_bound_refuses_nothing_wrongly() -> eyre::Result<()> {
    let program = |operands: usize| {
        let operands = (0..operands)
            .map(|index| format!(".Values.g{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        formatdoc! {r#"
            {{{{- $message := false }}}}
            {{{{- if and {operands} }}}}{{{{ $message = .Values.result }}}}{{{{ end }}}}
            {{{{- if $message }}}}{{{{ if .Values.selected }}}}{{{{ fail "selected" }}}}{{{{ end }}}}{{{{ end }}}}
            {CONFIG_MAP}"#}
    };
    let flags = |count: usize, result: Value, selected: bool| {
        let mut document = (0..count)
            .map(|index| (format!("g{index}"), json!(true)))
            .collect::<serde_json::Map<_, _>>();
        document.insert("result".to_owned(), result);
        document.insert("selected".to_owned(), json!(selected));
        Value::Object(document)
    };
    check(
        &chart(&json!({}), "", &program(3)),
        &[
            (flags(0, json!(true), true), true),
            (flags(2, json!(true), true), true),
            (flags(3, json!(false), true), true),
            (flags(3, json!(true), false), true),
            (flags(3, json!(true), true), false),
        ],
    )?;

    let directory = ScratchDir::new("template-behavior")?;
    write(&chart(&json!({}), "", &program(129)), directory.path())?;
    let runner = HelmRunner::shared()?;
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let helm = PinnedHelmChart::prepare(runner, directory.path())?;
    let schema = kubernetes.generated_schema(directory.path(), recovered_only(), true)?;
    for document in [
        json!({"selected": true}),
        flags(0, json!(true), true),
        flags(128, json!(true), true),
        flags(129, json!(false), true),
    ] {
        sim_assert_eq!(
            have: kubernetes.judge_overlay(runner, &helm, &document, &schema, false)?,
            want: Verdicts { helm: true, schema: true },
            "Helm renders and the surviving selected arm admits {document}"
        );
    }
    // Closed root refuses an unread key, proving `selected` survived instead of collapsing to false.
    let unknown =
        kubernetes.judge_overlay(runner, &helm, &json!({"unknownKey": true}), &schema, false)?;
    sim_assert_eq!(
        have: unknown,
        want: Verdicts { helm: true, schema: false },
        "closed root rejects an unread key so `selected` acceptance is non-vacuous"
    );
    // Real Helm aborts when all 129 operands and `result` and `selected` hold; widening may accept.
    let aborting = kubernetes.judge_overlay(
        runner,
        &helm,
        &flags(129, json!(true), true),
        &schema,
        false,
    )?;
    assert!(!aborting.helm, "Helm must abort when all 129 guards hold");
    Ok(())
}

/// The last assignment whose guard holds decides, over any number of them.
#[test]
fn the_last_assignment_that_runs_decides() -> eyre::Result<()> {
    let mut program = String::from("{{- $message := false }}");
    for index in 0..6 {
        write!(
            program,
            "{{{{ if .Values.g{index} }}}}{{{{ $message = .Values.r{index} }}}}{{{{ end }}}}"
        )?;
    }
    write!(
        program,
        "{{{{ if $message }}}}{{{{ fail \"selected\" }}}}{{{{ end }}}}\n{CONFIG_MAP}"
    )?;
    check(
        &chart(&json!({}), "", &program),
        &[
            (json!({}), true),
            (json!({"g0": true, "r0": true}), false),
            (json!({"g0": true}), true),
            (json!({"r0": true}), true),
            (json!({"g0": true, "r0": true, "g5": true}), true),
            (
                json!({"g0": true, "r0": true, "g5": true, "r5": true}),
                false,
            ),
            (json!({"g5": true, "r5": true}), false),
        ],
    )
}

/// The arms behind the first ones of a long chain keep the type of the value they select.
/// Red (long-chain): R3b loses branch selection guards past a chain of 130 `else if` arms.
#[test]
fn a_long_branch_chain_keeps_the_types_of_its_later_arms() -> eyre::Result<()> {
    let mut program = String::from("{{- $value := .Values.input -}}\n");
    for index in 0..130 {
        writeln!(
            program,
            "{{{{- {keyword} eq .Values.branch \"b{index}\" -}}}}{{{{- $value = {value} -}}}}",
            keyword = if index == 0 { "if" } else { "else if" },
            value = if index == 0 { "80" } else { ".Values.input" },
        )?;
    }
    write!(
        program,
        "{{{{- end -}}}}\n{SERVICE}  - port: {{{{ $value }}}}\n"
    )?;
    check(
        &chart(&json!({"input": 90, "branch": "b1"}), "", &program),
        &[
            (json!({}), true),
            (json!({"branch": "b0", "input": "a"}), true),
            (json!({"branch": "b1", "input": "a"}), false),
            (json!({"branch": "none", "input": "a"}), false),
        ],
    )
}

#[test]
fn break_keeps_the_first_candidate() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"worker": {}}),
            indoc! {r#"
                {{- define "select.context" -}}
                {{- $result := dict -}}
                {{- range . -}}
                  {{- if and (hasKey . "securityContexts") (hasKey .securityContexts "pod") .securityContexts.pod -}}
                    {{- $result = .securityContexts.pod -}}
                    {{- break -}}
                  {{- end -}}
                  {{- if and (hasKey . "securityContext") .securityContext -}}
                    {{- $result = .securityContext -}}
                    {{- break -}}
                  {{- end -}}
                {{- end -}}
                {{- toYaml $result -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {POD}  securityContext:
                    {{{{- include "select.context" (list .Values.worker .Values) | nindent 4 }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (
                json!({"worker": {"securityContexts": {"pod": {"runAsUser": 1}}}}),
                true,
            ),
            (
                json!({"worker": {"securityContexts": {"pod": {"runAsUser": "a"}}}}),
                false,
            ),
            (
                json!({"worker": {
                    "securityContexts": {"pod": {"runAsUser": 1}},
                    "securityContext": {"runAsUser": "a"},
                }}),
                true,
            ),
            (
                json!({"worker": {
                    "securityContexts": {"pod": {}},
                    "securityContext": {"runAsUser": "a"},
                }}),
                false,
            ),
            (json!({"worker": {"securityContexts": "a"}}), false),
            (json!({"securityContext": {"runAsUser": "a"}}), false),
            (
                json!({
                    "securityContext": {"runAsUser": "a"},
                    "worker": {"securityContext": {"runAsUser": 1}},
                }),
                true,
            ),
        ],
    )
}

#[test]
fn continue_skips_the_rest_of_one_item() -> eyre::Result<()> {
    check(
        &chart(
            &json!({
                "first": {"skip": false, "payload": "a"},
                "second": {"skip": false, "payload": "b"},
            }),
            indoc! {r#"
                {{- define "loop" -}}
                {{- range . -}}
                  {{- if .skip -}}{{- continue -}}{{- end -}}
                  {{- .payload | trunc 5 -}}
                {{- end -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {CONFIG_MAP}data:
                  a: x{{{{ include "loop" (list .Values.first .Values.second) }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"first": {"payload": 7}}), false),
            (json!({"second": {"payload": 7}}), false),
            (json!({"first": {"skip": true, "payload": 7}}), true),
            (json!({"second": {"skip": true, "payload": 7}}), true),
            (
                json!({"first": {"skip": true}, "second": {"payload": 7}}),
                false,
            ),
            (json!({"first": "a"}), false),
        ],
    )
}

#[test]
fn break_keeps_the_first_value_that_is_not_null() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            indoc! {r#"
                {{- define "first" -}}
                {{- $result := "" -}}
                {{- range . -}}
                  {{- if not (kindIs "invalid" .) -}}
                    {{- $result = . -}}
                    {{- break -}}
                  {{- end -}}
                {{- end -}}
                {{- $result | trunc 5 -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {CONFIG_MAP}data:
                  a: x{{{{ include "first" (list .Values.primary .Values.fallback) }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"primary": "a", "fallback": 7}), true),
            (json!({"primary": "", "fallback": 7}), true),
            (json!({"primary": 0, "fallback": "a"}), false),
            (json!({"primary": false, "fallback": "a"}), false),
            (json!({"primary": [], "fallback": "a"}), false),
            (json!({"primary": 7, "fallback": "a"}), false),
            (json!({"primary": null, "fallback": 7}), false),
            (json!({"primary": null, "fallback": "a"}), true),
        ],
    )
}

#[test]
fn a_merge_layer_with_a_default_may_be_missing() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            indoc! {r#"
                {{- define "json-pass" -}}
                {{- toJson . -}}
                {{- end -}}
                {{- define "load" -}}
                {{- $doc := dict "apiVersion" "v1" "kind" "ConfigMap" "metadata" (dict "name" "x") -}}
                {{- $doc = mergeOverwrite $doc (deepCopy (.merge | default dict)) -}}
                {{- get (include "json-pass" (dict "doc" $doc) | fromJson) "doc" | toYaml -}}
                {{- end -}}
            "#},
            indoc! {r#"
                {{- with .Values.configMap }}
                {{- include "load" . }}
                {{- end }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"configMap": {"name": "a"}}), true),
            (json!({"configMap": {"name": "a", "merge": null}}), true),
            (json!({"configMap": {"merge": {"data": {"a": "b"}}}}), true),
            (json!({"configMap": {"merge": "a"}}), false),
            (json!({"configMap": {"merge": ["a"]}}), false),
            (json!({"configMap": "a"}), false),
        ],
    )
}

#[test]
fn a_value_that_starts_a_printf_token_keeps_its_place() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            indoc! {r#"
                {{- define "image" -}}
                {{- $repository := .Values.primary | default .Values.fallback -}}
                {{- printf "%s:tag" $repository -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {CONFIG_MAP}data:
                  image: {{{{ include "image" . }}}}
            "#},
        ),
        &[
            (json!({"primary": "a"}), true),
            (json!({"fallback": "a"}), true),
            (json!({"primary": "a: b"}), false),
            (json!({"fallback": "a: b"}), false),
            (json!({"primary": ["a"]}), false),
            (json!({"fallback": ["a"]}), false),
            (json!({"primary": "a", "fallback": ["a"]}), true),
        ],
    )
}

#[test]
fn a_null_list_behind_a_fixed_item_breaks_the_document() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"kind": "DaemonSet", "mounts": [{"name": "a", "mountPath": "/a"}]}),
            indoc! {r#"
                {{- define "pod" -}}
                volumeMounts:
                  - name: config
                    mountPath: /config
                {{- if eq .Values.kind "DaemonSet" }}
                  {{- toYaml .Values.mounts | nindent 2 }}
                {{- end }}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {POD}    {{{{- include "pod" . | nindent 4 }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"mounts": null}), false),
            (json!({"mounts": null, "kind": "Deployment"}), true),
            (json!({"mounts": []}), false),
            (json!({"mounts": "a"}), false),
            (json!({"mounts": [{"name": 7, "mountPath": "/a"}]}), false),
        ],
    )
}

#[test]
fn values_keep_their_types_through_a_json_helper() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"port": 80}),
            indoc! {r#"
                {{- define "roundtrip" -}}
                {{- $params := fromJson (toJson .) -}}
                {{- $doc := pick $params "doc" -}}
                {{- toJson $doc -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {{{{- $decoded := include "roundtrip" (dict "doc" .Values) | fromJson }}}}
                {SERVICE}  - port: {{{{ $decoded.doc.port }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"port": "a"}), false),
            (json!({"port": [80]}), false),
        ],
    )
}

/// External-dns takes the provider as a text or as a map with a name.
/// Red (program-text): R3b does not track the rendered string result of `tpl (include ...)` in
/// comparisons.
#[test]
fn a_program_result_compares_like_the_text_it_prints() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"provider": {"name": "aws"}}),
            indoc! {r#"
                {{- define "provider.name" -}}
                {{- if eq (typeOf .Values.provider) "string" -}}
                {{- .Values.provider -}}
                {{- else -}}
                {{- .Values.provider.name -}}
                {{- end -}}
                {{- end -}}
            "#},
            indoc! {r#"
                {{- $name := tpl (include "provider.name" .) $ -}}
                {{- if eq $name "webhook" -}}{{- fail "webhook selected" -}}{{- end -}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"provider": "aws"}), true),
            (json!({"provider": "webhook"}), false),
            (json!({"provider": {"name": "webhook"}}), false),
            (json!({"provider": 7}), false),
        ],
    )
}

#[test]
fn a_null_map_before_fixed_entries_breaks_the_document() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"enabled": true, "controller": "a", "annotations": {"a": "b"}}),
            "",
            indoc! {r#"
                {{- if .Values.enabled }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                  annotations:
                {{ toYaml .Values.annotations | indent 4 }}
                {{- if .Values.internalTls }}
                    backend-protocol: "HTTPS"
                {{- end }}
                {{- if eq .Values.controller "ncp" }}
                    use-regex: "true"
                {{- end }}
                {{- end }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"annotations": null}), true),
            (json!({"annotations": null, "internalTls": true}), false),
            (json!({"annotations": null, "controller": "ncp"}), false),
            (
                json!({"annotations": null, "internalTls": true, "enabled": false}),
                true,
            ),
            (json!({"internalTls": true, "controller": "ncp"}), true),
            (json!({"annotations": {"a": 7}}), false),
        ],
    )
}

#[test]
fn a_nested_branch_writes_into_the_mapping_around_it() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            "",
            &formatdoc! {r#"
                {CONFIG_MAP}{{{{- if .Values.enabled }}}}
                data:
                  before: fixed
                  {{{{- if .Values.force }}}}
                  password: {{{{ required "password is required" .Values.password }}}}
                  {{{{- else }}}}
                  password: generated
                  {{{{- end }}}}
                  after: fixed
                {{{{- end }}}}
            "#},
        ),
        &[
            (json!({"force": true}), true),
            (json!({"enabled": true}), true),
            (json!({"enabled": true, "force": true}), false),
            (
                json!({"enabled": true, "force": true, "password": "a"}),
                true,
            ),
            (
                json!({"enabled": true, "force": true, "password": 7}),
                false,
            ),
            (json!({"enabled": true, "password": 7}), true),
        ],
    )
}

/// The item belongs to `env` of the first container (`EnvVar`, which accepts `value`), or to
/// `containers` (`Container`, which rejects `value`) when that one is absent.
#[test]
fn an_item_behind_a_branch_joins_the_list_that_is_open() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"first": true, "next": "a", "val": "b"}),
            "",
            indoc! {"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                  {{ if .Values.first }}
                  - name: first
                    env:
                      - name: old
                  {{ end }}
                      - name: {{ .Values.next }}
                        value: {{ .Values.val }}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"val": "c"}), true),
            (json!({"next": 7}), false),
            (json!({"val": 7}), false),
            (json!({"first": false}), false),
        ],
    )?;
    check(
        &chart(
            &json!({"first": true, "next": "a"}),
            "",
            indoc! {"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                  {{ if .Values.first }}
                  - name: first
                    env:
                      - name: old
                  {{ end }}
                      - name: {{ .Values.next }}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"first": false}), true),
            (json!({"next": 7}), false),
            (json!({"next": 7, "first": false}), false),
        ],
    )
}

/// `prefix` is a field of an `envFrom` item and of no `env` item.
#[test]
fn an_item_goes_under_the_key_its_branch_left_open() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"direct": false, "prefix": "a"}),
            "",
            indoc! {"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                  {{ if .Values.direct }}
                  - name: a
                    env:
                  {{ else }}
                  - name: b
                    envFrom:
                  {{ end }}
                    - prefix: {{ .Values.prefix }}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"prefix": 7}), false),
            (json!({"direct": true}), false),
        ],
    )
}

#[test]
fn a_field_behind_a_nested_branch_stays_in_its_item() -> eyre::Result<()> {
    let values = json!({"key": "a", "port": 80});
    check(
        &chart(
            &values,
            "",
            &formatdoc! {r#"
                {POD}  {{{{- if .Values.direct }}}}
                    image: direct
                  {{{{- else }}}}
                    ports:
                    - name: {{{{ required "key is required" .Values.key }}}}
                    {{{{- if .Values.address }}}}
                      hostIP: {{{{ tpl .Values.address . }}}}
                    {{{{- else }}}}
                      hostIP: fallback
                    {{{{- end }}}}
                      containerPort: {{{{ .Values.port }}}}
                  {{{{- end }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"key": null}), false),
            (json!({"key": null, "direct": true}), true),
            (json!({"address": 7}), false),
            (json!({"address": 7, "direct": true}), true),
            (json!({"port": "a"}), false),
            (json!({"port": "a", "address": "b"}), false),
            (json!({"port": "a", "direct": true}), true),
        ],
    )?;
    check(
        &chart(
            &values,
            "",
            &formatdoc! {r#"
                {POD}    ports:
                    -
                    {{{{- if .Values.direct }}}}
                      name: direct
                    {{{{- else }}}}
                      name: {{{{ required "key is required" .Values.key }}}}
                    {{{{- if .Values.address }}}}
                      hostIP: {{{{ tpl .Values.address . }}}}
                    {{{{- else }}}}
                      hostIP: fallback
                    {{{{- end }}}}
                    {{{{- end }}}}
                      containerPort: {{{{ .Values.port }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"key": null}), false),
            (json!({"key": null, "direct": true}), true),
            (json!({"address": 7}), false),
            (json!({"address": 7, "direct": true}), true),
            (json!({"port": "a"}), false),
            (json!({"port": "a", "direct": true}), false),
        ],
    )
}

/// An environment is a list, or a map that is merged into one item, or an empty list when absent.
/// Red (list-in-branch / merged-map): R3b loses the `EnvVar` types on both the list branch and the merged-map branch.
#[test]
fn an_environment_list_is_checked_beside_its_map_form() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            "",
            &formatdoc! {r#"
                {POD}    env:
                    {{{{- if .Values.env }}}}
                    {{{{- if kindIs "map" .Values.env }}}}
                    - {{{{ merge (dict "name" "MERGED") .Values.env | toYaml | nindent 6 }}}}
                    {{{{- else }}}}
                    {{{{- toYaml .Values.env | nindent 4 }}}}
                    {{{{- end }}}}
                    {{{{- else }}}}
                    {{{{- toYaml (list) | nindent 6 }}}}
                    {{{{- end }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"env": []}), true),
            (json!({"env": null}), true),
            (json!({"env": false}), true),
            (json!({"env": [{"name": "a", "value": "b"}]}), true),
            (json!({"env": {"value": "b"}}), true),
            (json!({"env": {"value": 7}}), false),
            (json!({"env": "a"}), false),
            (json!({"env": [7]}), false),
            (json!({"env": [{"name": "a", "value": 7}]}), false),
        ],
    )
}

#[test]
fn scalar_and_structured_helpers_keep_their_fields() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"appName": "a"}),
            indoc! {r#"
                {{- define "demo.fullname" -}}
                {{- if .Values.fullnameOverride -}}
                {{- .Values.fullnameOverride | trunc 63 -}}
                {{- else -}}
                {{- .Release.Name -}}
                {{- end -}}
                {{- end -}}
                {{- define "demo.labels" -}}
                app: {{ .Values.appName }}
                {{- end -}}
            "#},
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: {{ include "demo.fullname" . }}
                  labels: {{- include "demo.labels" . | nindent 4 }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"fullnameOverride": "b"}), true),
            (json!({"fullnameOverride": 0}), true),
            (json!({"fullnameOverride": 7}), false),
            (json!({"appName": 7}), false),
            (json!({"appName": null}), true),
            (json!({"appName": {"a": "b"}}), true),
        ],
    )
}

/// `quote` takes every item, so only the collection itself is checked.
#[test]
fn quoted_items_of_a_list_or_map_are_free() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            "",
            &formatdoc! {"
                {POD}    args:
                      {{{{- range .Values.args }}}}
                      - {{{{ . | quote }}}}
                      {{{{- end }}}}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"args": ["a", 7]}), true),
            (json!({"args": {"a": 7}}), true),
            (json!({"args": "a"}), false),
        ],
    )
}

/// The Bitnami label helpers consume `nameOverride` on their own, not through the custom labels.
#[test]
fn a_name_is_checked_whatever_the_custom_labels_hold() -> eyre::Result<()> {
    let mut files = chart(
        &json!({"networkPolicy": {"enabled": true}, "commonLabels": {}, "nameOverride": ""}),
        "",
        indoc! {r#"
            {{- if .Values.networkPolicy.enabled }}
            apiVersion: networking.k8s.io/v1
            kind: NetworkPolicy
            metadata:
              name: {{ template "common.names.fullname" . }}
              labels: {{- include "common.labels.standard" ( dict "customLabels" .Values.commonLabels "context" $ ) | nindent 4 }}
            spec:
              podSelector:
                matchLabels: {{- include "common.labels.matchLabels" ( dict "customLabels" .Values.commonLabels "context" $ ) | nindent 6 }}
            {{- end }}
        "#},
    );
    let helpers = test_util::workspace_testdata().join("charts/common/templates");
    for (path, name) in [
        ("templates/_labels.tpl", "_labels.tpl"),
        ("templates/_names.tpl", "_names.tpl"),
        ("templates/_tplvalues.tpl", "_tplvalues.tpl"),
    ] {
        files.push((path, fs::read_to_string(helpers.join(name))?));
    }
    let labels = json!({"a": "b"});
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"nameOverride": "a", "commonLabels": labels}), true),
            (json!({"nameOverride": 0, "commonLabels": labels}), true),
            (json!({"nameOverride": 7}), false),
            (json!({"nameOverride": 7, "commonLabels": labels}), false),
            (
                json!({"nameOverride": 7, "commonLabels": {"app.kubernetes.io/name": "b"}}),
                false,
            ),
            (
                json!({"nameOverride": 7, "networkPolicy": {"enabled": false}}),
                true,
            ),
        ],
    )
}

/// Temporal looks its annotations and labels up by a computed key and quotes every value.
#[test]
fn annotations_found_by_a_computed_key_are_ranged() -> eyre::Result<()> {
    check(
        &chart(
            &json!({
                "admintools": {"podAnnotations": {}, "podLabels": {}},
                "additionalAnnotations": {},
                "additionalLabels": {},
            }),
            indoc! {r#"
                {{- define "annotations" -}}
                {{- $global := index . 0 -}}
                {{- $scope := index . 1 -}}
                {{- $component := "server" -}}
                {{- if (or (eq $scope "admintools") (eq $scope "web")) -}}
                {{- $component = $scope -}}
                {{- end -}}
                {{- with index . 2 -}}
                {{- $key := printf "%sAnnotations" . -}}
                {{- $componentAnnotations := (index $global.Values $component $key) -}}
                {{- $scopeAnnotations := dict -}}
                {{- if hasKey (index $global.Values $component) $scope -}}
                {{- $scopeAnnotations = (index $global.Values $component $scope $key) -}}
                {{- end -}}
                {{- range $name, $value := merge $scopeAnnotations $componentAnnotations }}
                {{ $name }}: {{ $value | quote }}
                {{- end -}}
                {{- end -}}
                {{- range $name, $value := $global.Values.additionalAnnotations }}
                {{ $name }}: {{ $value | quote }}
                {{- end -}}
                {{- end -}}

                {{- define "labels" -}}
                {{- $global := index . 0 -}}
                {{- $scope := index . 1 -}}
                {{- $component := "server" -}}
                {{- if (or (eq $scope "admintools") (eq $scope "web")) -}}
                {{- $component = $scope -}}
                {{- end -}}
                {{- with index . 2 -}}
                {{- $key := printf "%sLabels" . -}}
                {{- $componentLabels := (index $global.Values $component $key) -}}
                {{- $scopeLabels := dict -}}
                {{- if hasKey (index $global.Values $component) $scope -}}
                {{- $scopeLabels = (index $global.Values $component $scope $key) -}}
                {{- end -}}
                {{- range $name, $value := merge $scopeLabels $componentLabels }}
                {{ $name }}: {{ $value | quote }}
                {{- end -}}
                {{- end -}}
                {{- range $name, $value := $global.Values.additionalLabels }}
                {{ $name }}: {{ $value | quote }}
                {{- end -}}
                {{- end -}}
            "#},
            &formatdoc! {r#"
                {CONFIG_MAP}  annotations:
                    {{{{- include "annotations" (list $ "admintools" "pod") | nindent 4 }}}}
                  labels:
                    {{{{- include "labels" (list $ "admintools" "pod") | nindent 4 }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"admintools": {"podAnnotations": {"a": "b"}}}), true),
            (json!({"admintools": {"podAnnotations": {"a": 7}}}), true),
            (json!({"admintools": {"podAnnotations": "a"}}), false),
            (json!({"admintools": {"podLabels": {"a": "b"}}}), true),
            (json!({"admintools": {"podLabels": {"a": 7}}}), true),
            (json!({"admintools": {"podLabels": "a"}}), false),
            (json!({"admintools": null}), false),
            (json!({"additionalAnnotations": {"a": 7}}), true),
            (json!({"additionalAnnotations": "a"}), false),
            (json!({"additionalLabels": {"a": 7}}), true),
            (json!({"additionalLabels": "a"}), false),
        ],
    )
}

/// Bitnami's `common.tplvalues.merge` merges a list of label maps (`podLabels` and `commonLabels`)
/// before passing them to `common.labels.standard`.
/// Red (merged-map): R3b loses the metadata label string-map contract for both `podLabels` and
/// `commonLabels` merged through `common.tplvalues.merge`.
#[test]
fn merged_label_list_items_keep_their_string_map_type() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"podLabels": {}, "commonLabels": {}}),
            indoc! {r#"
                {{- define "common.tplvalues.render" -}}
                {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
                {{- if contains "{{" (toJson .value) }}
                  {{- if .scope }}
                      {{- tpl (cat "{{- with $.RelativeScope -}}" $value "{{- end }}") (merge (dict "RelativeScope" .scope) .context) }}
                  {{- else }}
                    {{- tpl $value .context }}
                  {{- end }}
                {{- else }}
                    {{- $value }}
                {{- end }}
                {{- end -}}

                {{- define "common.tplvalues.merge" -}}
                {{- $dst := dict -}}
                {{- range .values -}}
                {{- $dst = include "common.tplvalues.render" (dict "value" . "context" $.context "scope" $.scope) | fromYaml | merge $dst -}}
                {{- end -}}
                {{ $dst | toYaml }}
                {{- end -}}

                {{- define "common.names.name" -}}demo{{- end -}}
                {{- define "common.names.chart" -}}demo{{- end -}}

                {{- define "common.labels.standard" -}}
                {{- $default := dict "app.kubernetes.io/name" (include "common.names.name" .context) "helm.sh/chart" (include "common.names.chart" .context) -}}
                {{ template "common.tplvalues.merge" (dict "values" (list .customLabels $default) "context" .context) }}
                {{- end -}}
            "#},
            indoc! {r#"
                {{- $podLabels := include "common.tplvalues.merge" (dict "values" (list .Values.podLabels .Values.commonLabels) "context" .) }}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                  labels: {{- include "common.labels.standard" (dict "customLabels" $podLabels "context" .) | nindent 4 }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"podLabels": {"a": "b"}}), true),
            (json!({"commonLabels": {"a": "b"}}), true),
            (json!({"podLabels": {"a": 7}}), false),
            (json!({"commonLabels": {"a": 7}}), false),
        ],
    )
}

#[test]
fn chained_defaults_take_the_first_class_that_is_set() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"persistence": {"storageClass": ""}}),
            "",
            indoc! {r#"
                apiVersion: v1
                kind: PersistentVolumeClaim
                metadata:
                  name: x
                spec:
                  {{- $class := (.Values.global).storageClass | default .Values.persistence.storageClass | default (.Values.global).defaultStorageClass | default "" }}
                  {{- if $class }}
                  storageClassName: {{ $class }}
                  {{- end }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"global": {"storageClass": "a"}}), true),
            (json!({"global": {"storageClass": 7}}), false),
            (json!({"global": {"storageClass": 0}}), true),
            (json!({"persistence": {"storageClass": 7}}), false),
            (
                json!({"persistence": {"storageClass": 7}, "global": {"storageClass": "a"}}),
                true,
            ),
            (json!({"global": {"defaultStorageClass": 7}}), false),
            (
                json!({
                    "persistence": {"storageClass": "a"},
                    "global": {"defaultStorageClass": 7},
                }),
                true,
            ),
        ],
    )
}

/// The name and the key only select a Secret and never reach the output; the helper's returned
/// password value does reach the output (when not shadowed by a cluster `lookup`).
#[test]
fn only_the_password_of_a_lookup_helper_is_printed() -> eyre::Result<()> {
    // 1. Cluster `lookup` helper: `secretKey` and `fullnameOverride` never reach the output slot
    // (even unquoted), while `auth.password` abstains because a live cluster Secret could shadow it.
    check(
        &chart(
            &json!({"auth": {"password": "a", "secretKey": "k"}}),
            indoc! {r#"
                {{- define "demo.fullname" -}}
                {{- .Values.fullnameOverride | default "app" -}}
                {{- end -}}
                {{- define "demo.password" -}}
                {{- $password := "" -}}
                {{- $data := (lookup "v1" "Secret" "default" .secret).data -}}
                {{- if $data -}}
                {{- $password = index $data .key -}}
                {{- else if .defaultValue -}}
                {{- $password = .defaultValue | toString -}}
                {{- end -}}
                {{- printf "%s" $password -}}
                {{- end -}}
            "#},
            indoc! {r#"
                {{- $password := include "demo.password" (dict "secret" (include "demo.fullname" .) "key" .Values.auth.secretKey "defaultValue" .Values.auth.password) }}
                apiVersion: v1
                kind: Secret
                metadata:
                  name: x
                stringData:
                  password: {{ $password | quote }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"auth": {"password": 7}}), true),
            (json!({"auth": {"secretKey": 7}}), true),
            (json!({"auth": {"secretKey": {"a": "b"}}}), true),
            (json!({"fullnameOverride": 7}), true),
            (json!({"auth": null}), false),
        ],
    )?;

    // 2. Same local-assigned helper structure without cluster `lookup` and unquoted output:
    // proves `auth.password` reaches the output while `auth.secretKey` and `fullnameOverride` do not.
    check(
        &chart(
            &json!({"auth": {"password": "a", "secretKey": "k"}}),
            indoc! {r#"
                {{- define "demo.fullname" -}}
                {{- .Values.fullnameOverride | default "app" -}}
                {{- end -}}
                {{- define "demo.password" -}}
                {{- $password := "" -}}
                {{- if .override -}}
                {{- $password = .override -}}
                {{- else if .defaultValue -}}
                {{- $password = .defaultValue -}}
                {{- end -}}
                {{- printf "%s" $password -}}
                {{- end -}}
            "#},
            indoc! {r#"
                {{- $password := include "demo.password" (dict "secret" (include "demo.fullname" .) "key" .Values.auth.secretKey "defaultValue" .Values.auth.password) }}
                apiVersion: v1
                kind: Secret
                metadata:
                  name: x
                stringData:
                  password: {{ $password }}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"auth": {"password": "a: b"}}), false),
            (json!({"auth": {"password": 7}}), false),
            (json!({"auth": {"secretKey": "a: b"}}), true),
            (json!({"auth": {"secretKey": 7}}), true),
            (json!({"fullnameOverride": "a: b"}), true),
            (json!({"fullnameOverride": 7}), true),
            (json!({"auth": null}), false),
        ],
    )
}

#[test]
fn a_manifest_in_a_loop_needs_a_collection() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"services": ["a"]}),
            "",
            &formatdoc! {"
                {{{{- range .Values.services }}}}
                ---
                {CONFIG_MAP}{{{{- end }}}}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"services": []}), true),
            (json!({"services": {"a": 7}}), true),
            (json!({"services": "a"}), false),
        ],
    )
}

/// A helper of a dependency that can be off prints a map, or a text raw, inside a loop over a number.
/// Neither the dependency nor the loop is decided for the analysis, and the place still judges both
/// forms.
#[test]
fn a_dependency_prints_a_map_or_a_text_inside_a_loop() -> eyre::Result<()> {
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: lib
                    version: 0.1.0
                    condition: lib.enabled
            "}
            .to_owned(),
        ),
        ("values.yaml", "{count: 2, nodeSelector: {}}\n".to_owned()),
        (
            "charts/lib/Chart.yaml",
            "{apiVersion: v2, name: lib, version: 0.1.0}\n".to_owned(),
        ),
        (
            "charts/lib/templates/_render.tpl",
            indoc! {r#"
                {{- define "lib.render" -}}
                {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
                {{- if contains "{{" (toJson .value) }}
                  {{- tpl $value .context }}
                {{- else }}
                  {{- $value }}
                {{- end }}
                {{- end -}}
            "#}
            .to_owned(),
        ),
        (
            "templates/pod.yaml",
            indoc! {r#"
                {{- range $round := until (int .Values.count) }}
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  nodeSelector: {{- include "lib.render" (dict "value" $.Values.nodeSelector "context" $) | nindent 4 }}
                  containers:
                    - name: app
                      image: nginx
                ---
                {{- end }}
            "#}
            .to_owned(),
        ),
    ];
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"nodeSelector": {"a": "b"}}), true),
            (json!({"nodeSelector": "a: b"}), true),
            (json!({"nodeSelector": {"a": 1}}), false),
            (json!({"nodeSelector": 3}), false),
            (json!({"nodeSelector": "word"}), false),
            (json!({"count": 0, "nodeSelector": "word"}), true),
        ],
    )
}

/// A dependency that writes its defaults over its own values, and is off unless its condition holds.
/// Red (cross-file): R3b loses `configmap.yaml`'s nil-host checks on `child.defaults` and
/// `child.defaults.token` when `profile.yaml` also merges into `$.Values`.
#[test]
fn a_dependency_is_checked_only_while_it_is_enabled() -> eyre::Result<()> {
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: child
                    version: 0.1.0
                    condition: child.enabled
            "}
            .to_owned(),
        ),
        (
            "values.yaml",
            indoc! {"
                child:
                  enabled: true
                  defaults:
                    token:
                      value: fallback
                  profile:
                    name: demo
            "}
            .to_owned(),
        ),
        (
            "charts/child/Chart.yaml",
            "{apiVersion: v2, name: child, version: 0.1.0}\n".to_owned(),
        ),
        (
            "charts/child/values.yaml",
            indoc! {"
                enabled: true
                defaults:
                  token:
                    value: fallback
                profile:
                  name: demo
            "}
            .to_owned(),
        ),
        (
            "charts/child/templates/configmap.yaml",
            indoc! {r#"
                {{- $defaults := .Values.defaults -}}
                {{- $_ := unset .Values "defaults" -}}
                {{- $_ := set $ "Values" (mustMergeOverwrite $defaults $.Values) -}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: defaults
                data:
                  token: {{ .Values.token.value | quote }}
            "#}
            .to_owned(),
        ),
        (
            "charts/child/templates/profile.yaml",
            indoc! {r#"
                {{- $_ := mustMergeOverwrite $.Values (index $.Values "profile") -}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: profile
                data:
                  {{- if .Values.name }}
                  name: {{ .Values.name | b64enc | quote }}
                  {{- else }}
                  name: fallback
                  {{- end }}
            "#}
            .to_owned(),
        ),
    ];
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"child": {"profile": {"name": "a"}}}), true),
            (json!({"child": {"profile": {"name": ""}}}), true),
            (json!({"child": {"profile": {"name": 3}}}), false),
            (json!({"child": {"defaults": {"token": null}}}), false),
            (json!({"child": {"defaults": null}}), false),
            (
                json!({"child": {"enabled": false, "profile": {"name": 3}}}),
                true,
            ),
            (
                json!({"child": {"enabled": false, "defaults": {"token": null}}}),
                true,
            ),
            (json!({"child": {"enabled": false, "defaults": null}}), true),
        ],
    )
}

/// `fromJson` and `fromYaml` turn everything that is not a map into a map that holds the error, so
/// only the value itself must be a collection.
#[test]
fn a_decoded_round_trip_takes_any_value() -> eyre::Result<()> {
    let template = |value: &str, data: &str| {
        formatdoc! {"
            {{{{- $value := {value} }}}}
            {CONFIG_MAP}data:
              fixed: a
              {data}
        "}
    };
    let member = "a: {{ $value.name | quote }}";
    let range = "{{- range $value }}{{ end }}";
    let has_key = r#"b: {{ hasKey $value "name" | quote }}"#;
    let any_kind = [
        json!({"v": 7}),
        json!({"v": "a"}),
        json!({"v": ""}),
        json!({"v": true}),
        json!({"v": ["a"]}),
    ];
    for (data, takes_a_list) in [(member, false), (range, true), (has_key, false)] {
        let mut documents = vec![
            (json!({}), true),
            (json!({"v": {}}), true),
            (json!({"v": {"name": 7}}), true),
            (json!({"v": ["a"]}), takes_a_list),
            (json!({"v": "a"}), false),
            (json!({"v": ""}), false),
            (json!({"v": true}), false),
        ];
        // `--set` passes `7` as int64 (which `range` accepts), while `-f` passes float64 (ADR 0044).
        documents.push((json!({"v": 7}), takes_a_list));
        check(
            &chart(&json!({}), "", &template(".Values.v", data)),
            &documents,
        )
        .wrap_err(data)?;
        for value in [
            ".Values.v | toJson | fromJson",
            ".Values.v | toYaml | fromYaml",
        ] {
            // A read that aborts keeps the list of documents able to fail in both directions.
            let manifest = format!(
                "{{{{- $_ := .Values.map.member }}}}\n{}",
                template(value, data)
            );
            let documents = any_kind
                .iter()
                .map(|document| (document.clone(), true))
                .chain([(json!({"map": "a"}), false)])
                .collect::<Vec<_>>();
            check(&chart(&json!({"map": {}}), "", &manifest), &documents)
                .wrap_err_with(|| format!("{value}: {data}"))?;
        }
    }
    Ok(())
}

/// A plain slot takes every value whose printed text YAML reads as one text, both directly and
/// through `toString`.
/// Red (serialized-slot): R3b loses the `ConfigMap` string-value type when `.Values.v` passes
/// through `toString` into a plain YAML slot.
#[test]
fn a_plain_text_slot_takes_what_yaml_reads_as_text() -> eyre::Result<()> {
    let documents = [
        (json!({}), true),
        (json!({"v": "plain text"}), true),
        (json!({"v": {"a": 1}}), true),
        (json!({"v": "a: b"}), false),
        (json!({"v": " ["}), false),
        (json!({"v": "[\n"}), false),
        (json!({"v": "a: b\n  b: c"}), false),
        (json!({"v": 7}), false),
        (json!({"v": "7"}), false),
        (json!({"v": true}), false),
        (json!({"v": ["a"]}), false),
    ];
    let slot = |value: &str| {
        chart(
            &json!({"v": "a"}),
            "",
            &formatdoc! {"
                {CONFIG_MAP}data:
                  a: {{{{ {value} }}}}
            "},
        )
    };
    check(&slot(".Values.v"), &documents)?;
    check(&slot("toString .Values.v"), &documents)
}

/// `toYaml .Values.v | nindent 2` splices a structured YAML value into its destination slot
/// (`ConfigMap` `data` string map), unlike a raw scalar interpolation.
#[test]
fn a_yaml_serialized_splice_keeps_its_destination_type() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"v": {"a": "b"}}),
            "",
            &formatdoc! {"
                {CONFIG_MAP}data:
                {{{{ toYaml .Values.v | nindent 2 }}}}
            "},
        ),
        &[
            (json!({}), true),
            (json!({"v": {"a": "b"}}), true),
            (json!({"v": {"a": null}}), true),
            (json!({"v": {"a": 7}}), false),
            (json!({"v": "a"}), false),
            (json!({"v": ["a"]}), false),
            (json!({"v": 7}), false),
        ],
    )
}

/// The ingress helper that many charts copy takes its values as a `dict` argument.
const INGRESS_HELPER: &str = indoc! {r#"
    {{- define "common.ingress" -}}
    apiVersion: networking.k8s.io/v1
    kind: Ingress
    metadata:
      name: test
      {{- with .config.annotations }}
      annotations:
        {{- toYaml . | nindent 4 }}
      {{- end }}
    spec:
      {{- with .config.className }}
      ingressClassName: {{ . }}
      {{- end }}
      {{- if .config.tls }}
      tls:
        {{- range .config.tls }}
        - secretName: {{ .secretName }}
        {{- end }}
      {{- end }}
      rules:
        {{- range .config.hosts }}
        - host: {{ .host }}
          http:
            paths:
              {{- range .paths }}
              - path: {{ .path }}
                pathType: Prefix
                backend:
                  service:
                    name: x
                    port:
                      number: {{ $.ctx.Values.service.port }}
              {{- end }}
        {{- end }}
    {{- end -}}
"#};

fn ingress_chart<'a>() -> Files<'a> {
    chart(
        &json!({
            "ingress": {
                "enabled": true,
                "className": "nginx",
                "annotations": {"a": "b"},
                "tls": [{"secretName": "a"}],
                "hosts": [{"host": "a.example", "paths": [{"path": "/"}]}],
            },
            "service": {"port": 9000},
        }),
        INGRESS_HELPER,
        indoc! {r#"
            {{- with .Values.ingress -}}
            {{- if .enabled -}}
            {{ include "common.ingress" (dict "ctx" $ "config" .) }}
            {{- end -}}
            {{- end -}}
        "#},
    )
}

#[test]
fn a_shared_ingress_helper_keeps_the_types_of_its_fields() -> eyre::Result<()> {
    check(
        &ingress_chart(),
        &[
            (json!({}), true),
            (json!({"ingress": {"className": "b"}}), true),
            (json!({"ingress": {"className": 0}}), true),
            (json!({"ingress": {"className": 7}}), false),
            (json!({"ingress": {"className": 7, "enabled": false}}), true),
            (json!({"ingress": {"annotations": {"a": 7}}}), false),
            (json!({"ingress": {"annotations": "a"}}), false),
            (json!({"ingress": {"tls": "a"}}), false),
            (json!({"ingress": {"hosts": [{"paths": "a"}]}}), false),
        ],
    )
}

/// Requests and limits are open maps of quantities.
#[test]
fn resources_take_any_name_with_a_quantity() -> eyre::Result<()> {
    check(
        &chart(
            &json!({"resources": {"limits": {"cpu": "500m"}, "requests": {"cpu": "100m"}}}),
            "",
            &formatdoc! {"
                {POD}    resources:
                      {{{{- toYaml .Values.resources | nindent 6 }}}}
            "},
        ),
        &[
            (json!({}), true),
            (
                json!({"resources": {"limits": {"example.com/gpu": 1}}}),
                true,
            ),
            (
                json!({"resources": {"requests": {"example.com/gpu": "1"}}}),
                true,
            ),
            (json!({"resources": {"limits": {"cpu": true}}}), false),
            (json!({"resources": {"requests": {"cpu": [1]}}}), false),
            (json!({"resources": {"limits": "a"}}), false),
        ],
    )
}

/// Reading a map by member and by index is no use of the map as text.
#[test]
fn a_map_read_by_member_and_by_index_stays_a_map() -> eyre::Result<()> {
    check(
        &chart(
            &json!({}),
            "",
            &formatdoc! {r#"
                {{{{- $global := ((.Values.versions).app).global -}}}}
                {{{{- $api := index ((.Values.versions).app | default dict) "api" -}}}}
                {CONFIG_MAP}data:
                  version: {{{{ $api | default $global | default .Chart.Version | quote }}}}
            "#},
        ),
        &[
            (json!({}), true),
            (json!({"versions": {}}), true),
            (json!({"versions": {"app": null}}), true),
            (
                json!({"versions": {"app": {"global": 7, "api": "a"}}}),
                true,
            ),
            (json!({"versions": {"app": "a"}}), false),
            (json!({"versions": {"app": ["a"]}}), false),
            (json!({"versions": "a"}), false),
        ],
    )
}

/// The NATS chart lets a helper write defaults into `.Values` before anything reads them.
#[test]
fn a_helper_that_writes_a_default_leaves_the_value_free() -> eyre::Result<()> {
    let account = indoc! {r#"
        {{- include "demo.defaultValues" . }}
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: {{ .Values.serviceAccount.name | quote }}
          labels:
            {{- toYaml .Values.serviceAccount.labels | nindent 4 }}
    "#};
    let documents = [
        (json!({}), true),
        (json!({"serviceAccount": {"name": "a"}}), true),
        (json!({"serviceAccount": {"name": 7}}), true),
        (json!({"serviceAccount": {"name": {"a": "b"}}}), true),
        (json!({"serviceAccount": {"labels": {"a": "b"}}}), true),
        (json!({"serviceAccount": {"labels": {"a": 7}}}), false),
        (json!({"serviceAccount": null}), false),
        (json!({"serviceAccount": "a"}), false),
        (json!({"serviceAccount": []}), false),
    ];
    let values = json!({"serviceAccount": {"name": null, "labels": {}}, "other": null});
    check(
        &chart(
            &values,
            indoc! {r#"
                {{- define "demo.defaultValues" }}
                {{- with .Values }}
                {{- $_ := set .serviceAccount "name" (.serviceAccount.name | default "app") }}
                {{- end }}
                {{- end }}
            "#},
            account,
        ),
        &documents,
    )?;
    let written_from_another_key = [(json!({"other": 7}), true), (json!({"other": "a"}), true)];
    check(
        &chart(
            &values,
            indoc! {r#"
                {{- define "demo.defaultValues" }}
                {{- with .Values }}
                {{- $_ := set .serviceAccount "name" (printf "%s" (.other | default "app")) }}
                {{- end }}
                {{- end }}
            "#},
            account,
        ),
        &[&documents[..], &written_from_another_key[..]].concat(),
    )
}

/// A root chart with one dependency under the alias `kid`.
fn aliased_dependency<'a>(child_values: &str, data: &str) -> Files<'a> {
    vec![
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: root
                version: 0.1.0
                dependencies:
                  - name: child
                    alias: kid
                    version: 0.1.0
            "}
            .to_owned(),
        ),
        ("values.yaml", "{}\n".to_owned()),
        (
            "charts/child/Chart.yaml",
            "{apiVersion: v2, name: child, version: 0.1.0}\n".to_owned(),
        ),
        ("charts/child/values.yaml", child_values.to_owned()),
        (
            "charts/child/templates/config.yaml",
            format!("{CONFIG_MAP}{data}"),
        ),
    ]
}

/// A global value that is no map is not copied into a dependency; root defaults and `hasKey`
/// reads follow Helm's coalesced child view while root `values.yaml` still passes `helm lint`.
#[test]
fn a_dependency_reads_its_own_values_and_the_shared_global() -> eyre::Result<()> {
    let mut files = aliased_dependency(
        "{foo: 1, global: {bar: true}}\n",
        indoc! {r#"
            data:
              foo: {{ .Values.foo | quote }}
              bar: {{ .Values.global.bar | quote }}
              has-bar: {{ hasKey .Values.global "bar" | quote }}
        "#},
    );
    for (path, content) in &mut files {
        if *path == "values.yaml" {
            *content = indoc! {"
                kid:
                  persistence:
                    enabled: true
            "}
            .to_owned();
        }
    }
    check(
        &files,
        &[
            (json!({}), true),
            (json!({"global": "a"}), true),
            (json!({"global": {"bar": "a"}}), true),
            (json!({"kid": {"foo": "a"}}), true),
            (json!({"kid": {"persistence": {"enabled": false}}}), true),
            (json!({"kid": {"global": "a"}}), false),
            (json!({"kid": {"global": ["a"]}}), false),
        ],
    )?;

    // Confirm the `helm lint` compatibility contract on the uncoalesced root `values.yaml`
    // (which omits `kid.global`, so the schema must accept it even though `kid.global: null`
    // aborts `helm template`).
    let directory = ScratchDir::new("template-behavior")?;
    write(&files, directory.path())?;
    let runner = HelmRunner::shared()?;
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let helm = PinnedHelmChart::prepare(runner, directory.path())?;
    let schema = kubernetes.generated_schema(directory.path(), recovered_only(), true)?;
    let root_lint_values = json!({"kid": {"persistence": {"enabled": true}}});
    assert!(
        schema.is_valid(&root_lint_values),
        "root values.yaml without kid.global must pass helm lint validation"
    );
    let null_global = helm.adjudicate(&json!({"kid": {"global": null}}))?;
    assert!(
        !null_global.rendered.success(),
        "helm template aborts when kid.global is null-deleted"
    );
    Ok(())
}

/// The chart as an editor on Windows saves it. Git gives every fixture of this repository Unix line
/// endings, so only this function shows what such a chart gets.
fn with_windows_line_endings(files: Files<'_>) -> Files<'_> {
    files
        .into_iter()
        .map(|(path, contents)| (path, contents.replace('\n', "\r\n")))
        .collect()
}

/// Red (line-endings / escape-newline): R3b accepts `enabled: "\\"` and `nameOverride: "a\nb"` on
/// both LF and CRLF forms of the loop-free chart.
#[test]
fn windows_line_endings_change_no_verdict() -> eyre::Result<()> {
    let lf = chart(
        &json!({"enabled": true, "replicas": 1, "nameOverride": null}),
        indoc! {r#"
            {{- define "root.name" -}}
            {{- default .Chart.Name .Values.nameOverride -}}
            {{- end -}}
        "#},
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ include "root.name" . }}
            data:
              enabled: "{{ .Values.enabled }}"
              {{- if .Values.replicas }}
              replicas: {{ .Values.replicas | quote }}
              {{- end }}
        "#},
    );
    let documents = [
        (json!({}), true),
        (json!({"nameOverride": "a"}), true),
        (json!({"nameOverride": 7}), false),
        (json!({"nameOverride": "7"}), false),
        (json!({"nameOverride": "a: b"}), false),
        (json!({"nameOverride": "a\nb"}), false),
        (json!({"nameOverride": ["a"]}), false),
        (json!({"enabled": "a\"b"}), false),
        (json!({"enabled": "\\"}), false),
        (json!({"enabled": {"a": "b"}}), true),
        (json!({"replicas": "a\"b"}), true),
    ];
    check(&lf, &documents)?;
    check(&with_windows_line_endings(lf), &documents)
}

/// Red (line-endings): R3b loses all field checks on a CRLF template that contains a loop.
#[test]
fn windows_line_endings_change_no_verdict_beside_a_loop() -> eyre::Result<()> {
    check(
        &with_windows_line_endings(chart(
            &json!({"hostNetwork": true, "image": "a:1", "args": ["a"]}),
            "",
            indoc! {"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  hostNetwork: {{ .Values.hostNetwork }}
                  containers:
                  - name: main
                    image: {{ .Values.image }}
                    args:
                    {{- range .Values.args }}
                    - {{ . }}
                    {{- end }}
            "},
        )),
        &[
            (json!({}), true),
            (json!({"args": ["a", "b"]}), true),
            (json!({"args": [7]}), false),
            (json!({"image": 7}), false),
            (json!({"hostNetwork": "a"}), false),
        ],
    )
}

/// The Istio charts merge the values of a user over defaults that the chart ships in one key,
/// directly and through a helper call.
/// Red (merged-map): R3b loses the `ConfigMap` `data` string-map type on `pilot.env` and
/// `_internal_defaults.pilot.env` after `mustMergeOverwrite`.
#[test]
fn values_merged_over_shipped_defaults_are_checked() -> eyre::Result<()> {
    let direct = formatdoc! {r#"
        {{{{- $defaults := .Values._internal_defaults }}}}
        {{{{- $_ := unset .Values "_internal_defaults" }}}}
        {{{{- $_ := set .Values "_original" (dict) }}}}
        {{{{- $_ := set $ "Values" (mustMergeOverwrite $defaults $.Values) }}}}
        {CONFIG_MAP}data:
          {{{{- with .Values.pilot.env }}}}
          {{{{- toYaml . | nindent 2 }}}}
          {{{{- end }}}}
    "#};
    let helper = formatdoc! {r#"
        {{{{- define "replace-original-root" }}}}
        {direct}
        {{{{- end }}}}
    "#};
    let documents = [
        (json!({}), true),
        (json!({"pilot": {"env": {"EXTRA": "a"}}}), true),
        (
            json!({"_internal_defaults": {"pilot": {"env": {"EXTRA": "a"}}}}),
            true,
        ),
        (json!({"pilot": {"env": null}}), true),
        (json!({"pilot": {"env": false}}), true),
        (json!({"pilot": {"env": 0}}), true),
        (json!({"pilot": {"env": ""}}), true),
        (json!({"pilot": {"env": {"A": 7}}}), false),
        (
            json!({"_internal_defaults": {"pilot": {"env": {"A": 7}}}}),
            false,
        ),
        (json!({"pilot": {"env": "a"}}), false),
        (json!({"pilot": "a"}), false),
        (json!({"_internal_defaults": 7}), false),
        (json!({"_internal_defaults": null}), false),
        (json!({"_internal_defaults": {"pilot": null}}), false),
    ];
    let defaults = json!({"_internal_defaults": {"pilot": {"env": {}}}});
    check(&chart(&defaults, "", &direct), &documents)?;
    check(
        &chart(
            &defaults,
            &helper,
            r#"{{ include "replace-original-root" $ }}"#,
        ),
        &documents,
    )
}

/// No Kubernetes release publishes a schema for the `List` envelope, so valid renders return
/// `Uncertain` while invalid inner `Ingress` items fail validation.
/// Red (loop-item): R3b loses the inner Ingress `host` string type when `kind: List` items are
/// generated inside `range ... until (.Values.replicas | int)`.
#[test]
fn resources_in_a_list_keep_their_types() -> eyre::Result<()> {
    let directory = ScratchDir::new("template-behavior")?;
    let files = chart(
        &json!({"replicas": 2, "host": "example.com"}),
        "",
        indoc! {"
            apiVersion: v1
            kind: List
            items:
            {{- range $index, $replica := until (.Values.replicas | int) }}
              - apiVersion: networking.k8s.io/v1
                kind: Ingress
                metadata:
                  name: {{ $.Release.Name }}-{{ $index }}
                spec:
                  rules:
                    - host: {{ $.Values.host }}
            {{- end }}
        "},
    );
    write(&files, directory.path())?;
    let runner = HelmRunner::shared()?;
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let helm = PinnedHelmChart::prepare(runner, directory.path())?;
    let schema = kubernetes.generated_schema(directory.path(), recovered_only(), true)?;
    let documents = [
        (json!({}), true),
        (json!({"host": "b"}), true),
        (json!({"replicas": 0, "host": 7}), true),
        (json!({"host": ["a"]}), false),
        (json!({"host": 7}), false),
        (json!({"host": "7"}), false),
        (json!({"host": true}), false),
    ];
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (document, accepted) in documents {
        let verdicts = kubernetes
            .judge_overlay_allowing_uncertain(runner, &helm, &document, &schema)
            .wrap_err_with(|| document.to_string())?;
        have.push((document.to_string(), verdicts));
        want.push((
            document.to_string(),
            Verdicts {
                helm: accepted,
                schema: accepted,
            },
        ));
    }
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// `tpl` runs the printed list, and its items still fill the host names of the route.
#[test]
fn a_list_run_through_tpl_keeps_the_types_of_its_items() -> eyre::Result<()> {
    let route = |enabled: bool, hostnames: Value| json!({"route": {"main": {"enabled": enabled, "hostnames": hostnames}}});
    check(
        &chart(
            &json!({"global": {}, "route": {"main": {"enabled": false, "hostnames": []}}}),
            "",
            indoc! {"
                {{- range $name, $route := .Values.route }}
                {{- if $route.enabled }}
                apiVersion: gateway.networking.k8s.io/v1
                kind: HTTPRoute
                metadata:
                  name: {{ $name }}
                spec:
                  {{- with $route.hostnames }}
                  hostnames:
                    {{- tpl (toYaml .) $ | nindent 4 }}
                  {{- end }}
                {{- end }}
                {{- end }}
            "},
        ),
        &[
            (route(true, json!(["*.example.com"])), true),
            (
                json!({
                    "global": {"environment": "prod"},
                    "route": {"main": {
                        "enabled": true,
                        "hostnames": ["{{ .Values.global.environment }}.example.com"]
                    }}
                }),
                true,
            ),
            (route(true, json!(["bad_host"])), false),
            (route(true, json!({"bad": true})), false),
            (route(true, json!([7])), false),
            (route(false, json!(["bad_host"])), true),
        ],
    )
}

/// The helper runs only for the file `prometheus.yml`, and there `tpl` asks for a text in every
/// item.
#[test]
fn tpl_needs_a_text_in_every_item_behind_a_selected_key() -> eyre::Result<()> {
    let urls = |items: Value| json!({"server": {"remoteWrite": items}});
    check(
        &chart(
            &json!({"server": {"remoteWrite": []}, "serverFiles": {"prometheus.yml": {}}}),
            indoc! {r#"
                {{- define "remoteWrite" -}}
                {{- $remoteWrites := list }}
                {{- range $remoteWrite := .Values.server.remoteWrite }}
                  {{- $remoteWrites = tpl $remoteWrite.url $ | set $remoteWrite "url" | append $remoteWrites }}
                {{- end -}}
                {{ toYaml $remoteWrites }}
                {{- end -}}
            "#},
            indoc! {r#"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: x
                data:
                  {{- $root := . -}}
                  {{- range $key, $value := .Values.serverFiles }}
                  {{ $key }}: |
                  {{- if eq $key "prometheus.yml" }}
                  {{- if $root.Values.server.remoteWrite }}
                  {{- include "remoteWrite" $root | nindent 4 }}
                  {{- end }}
                  {{- end }}
                  {{- end }}
            "#},
        ),
        &[
            (urls(json!([])), true),
            (urls(json!([{"url": "http://x"}])), true),
            (urls(json!([{"url": 7}])), false),
            (urls(json!([{}])), false),
            (
                json!({
                    "serverFiles": {"prometheus.yml": null, "other.yml": {}},
                    "server": {"remoteWrite": [{"url": 7}]},
                }),
                true,
            ),
        ],
    )
}

/// The vendored cert-manager ships only a template of its manifest, so it is no chart of the
/// corpus suites.
#[test]
fn cert_manager_fields_are_checked_while_they_render() -> eyre::Result<()> {
    let source = test_util::workspace_testdata().join("charts/cert-manager");
    let chart = ScratchDir::new("template-behavior")?;
    fs::create_dir(chart.path().join("templates"))?;
    fs::copy(source.join("values.yaml"), chart.path().join("values.yaml"))?;
    fs::write(
        chart.path().join("Chart.yaml"),
        "{apiVersion: v2, name: cert-manager, version: 1.0.0, appVersion: v1.0.0}\n",
    )?;
    for entry in fs::read_dir(source.join("templates"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::copy(
                entry.path(),
                chart.path().join("templates").join(entry.file_name()),
            )?;
        }
    }
    let probe =
        |enabled: bool| json!({"livenessProbe": {"enabled": enabled, "failureThreshold": "eight"}});
    let service =
        |enabled: bool| json!({"prometheus": {"enabled": enabled}, "serviceAnnotations": {"a": 7}});
    check_chart(
        chart.path(),
        &[
            (json!({}), true),
            (probe(true), false),
            (probe(false), true),
            (service(true), false),
            (service(false), true),
        ],
    )
}
