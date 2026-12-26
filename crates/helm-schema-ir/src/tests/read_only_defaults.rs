use std::sync::Arc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{ValuePattern, ValuesPath};
use indoc::indoc;
use serde_json::{Value as Json, json};
use test_util::prelude::sim_assert_eq;

use super::super::tests::execute_document;
use crate::analysis_db::IrAnalysisDb;

/// The values of the default `region` that a `tpl` program copied from it may hold and still
/// only read; `None` when no default of the region is such a program.
fn region(defines: &DefineIndex, defaults: Json) -> eyre::Result<Option<Arc<ValuePattern>>> {
    let db = IrAnalysisDb::with_policy(
        defines,
        crate::SymbolicPolicy {
            chart_defaults: Some(Arc::new(defaults)),
            ..crate::SymbolicPolicy::default()
        },
    );
    let execution = execute_document("{{ .Values.region }}", Some("templates/cm.yaml"), &db);
    let exit = execution.exits.first().ok_or_eyre("missing exit")?;
    Ok(exit
        .state
        .read_only_defaults()
        .and_then(|defaults| defaults.region(&ValuesPath::parse("region"))))
}

fn admits(pattern: &ValuePattern, value: &Json) -> eyre::Result<bool> {
    pattern.matches(value).ok_or_eyre("undecided pattern")
}

#[test]
fn a_region_admits_its_reading_defaults_at_their_nesting() -> eyre::Result<()> {
    let default = json!({
        "args": ["sh", "exec {{ .Release.Name }}"],
        "{{ .Release.Name }}-key": {"deep": [["{{ .Values.port }}"]]},
        "count": 3,
    });
    let pattern = region(&DefineIndex::new(), json!({"region": default}))?
        .ok_or_eyre("the region has a reading default")?;
    for (value, want) in [
        (default, true),
        (json!(null), true),
        (json!("plain"), true),
        (json!({"args": ["a", "b"], "other": [{"c": 1}]}), true),
        (json!({"args": ["exec {{ .Release.Name }}"]}), true),
        // Another action, even one that only reads, is the caller's own program.
        (json!({"args": ["exec {{ .Release.Service }}"]}), false),
        (json!({"args": ["exec {{ .Release.Name }} "]}), false),
        (json!({"{{ .Release.Service }}": 1}), false),
        // The pattern follows the nesting of the defaults, so a moved default leaves it.
        (json!("exec {{ .Release.Name }}"), false),
    ] {
        sim_assert_eq!(have: admits(&pattern, &value)?, want: want, "{value}");
    }
    Ok(())
}

/// The function catalogue decides what may write, so a new writer or an unknown function is
/// never taken for a reader.
#[test]
fn a_default_only_reads_when_the_catalogue_knows_every_call_as_reading() -> eyre::Result<()> {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "chart/templates/_helpers.tpl",
        indoc! {r#"
            {{ define "reads" }}{{ .Release.Name }}{{ end }}
            {{ define "writes" }}{{ if .Values.flag }}{{ $_ := set .Values "a" 1 }}{{ end }}{{ end }}
            {{ define "calls-writes" }}{{ include "writes" . }}{{ end }}
            {{ define "runs" }}{{ tpl .Values.program . }}{{ end }}
        "#},
    );
    for (program, want) in [
        (r"{{ .Release.Name }}", true),
        (
            r#"{{ if .Values.a }}{{ upper "x" }}{{ else }}{{ .Values.b.c }}{{ end }}"#,
            true,
        ),
        (r#"{{ include "reads" . }}"#, true),
        (r#"{{ $v := .Values.a }}{{ $_ := set $v "k" 1 }}"#, false),
        (r#"{{ $v := .Values.a }}{{ $_ := unset $v "k" }}"#, false),
        (r#"{{ $_ := merge .Values.a (dict "k" 1) }}"#, false),
        (r#"{{ $_ := mustMerge .Values.a (dict "k" 1) }}"#, false),
        (
            r#"{{ $_ := mergeOverwrite .Values.a (dict "k" 1) }}"#,
            false,
        ),
        (
            r#"{{ $_ := mustMergeOverwrite .Values.a (dict "k" 1) }}"#,
            false,
        ),
        (r#"{{ .Values.a | set .Values "k" }}"#, false),
        (r"{{ tpl .Values.program . }}", false),
        (r"{{ functionOfALaterRelease .Values.a }}", false),
        (r#"{{ include "writes" . }}"#, false),
        (r#"{{ include "calls-writes" . }}"#, false),
        (r#"{{ include "runs" . }}"#, false),
        (r"{{ include .Values.name . }}", false),
        (r#"{{ define "reads" }}x{{ end }}"#, false),
        // An action the text around it could finish.
        (r"{{ .Release.Name", false),
    ] {
        let pattern = region(&defines, json!({"region": program}))?;
        sim_assert_eq!(have: pattern.is_some(), want: want, "{program}");
    }
    Ok(())
}
