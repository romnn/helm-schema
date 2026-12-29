use helm_schema_ast::DefineIndex;
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use crate::ValueKind;
use crate::analysis_db::IrAnalysisDb;
use crate::value::tests::execute_document;

/// Two printed maps are decoded from the same two texts and select them in opposite order.
/// Each lists its rows in its own order, wherever the two texts lie in memory.
#[test]
fn decoded_captures_add_their_rows_in_the_order_of_selection() {
    let helpers = indoc! {r#"
        {{- define "first" -}}
        one: {{ .Values.one }}
        {{- end -}}
        {{- define "second" -}}
        two: {{ .Values.two }}
        {{- end -}}
    "#};
    let source = indoc! {r#"
        {{- $first := include "first" . | fromYaml -}}
        {{- $second := include "second" . | fromYaml -}}
        forward: {{ ternary $first $second .Values.flag | toYaml | nindent 2 }}
        backward: {{ ternary $second $first .Values.flag | toYaml | nindent 2 }}
    "#};
    let path = Some("templates/map.yaml");
    let mut defines = DefineIndex::new();
    defines.add_file_source("_helpers.tpl", helpers);
    let db = IrAnalysisDb::new(&defines);
    let execution = execute_document(source, path, &db);
    let contract =
        crate::fragment_eval::project_execution_at_offset(source, path, 0, &db, &execution);
    for (key, want) in [("forward", ["one", "two"]), ("backward", ["two", "one"])] {
        let mut have = contract
            .uses
            .iter()
            .filter(|row| {
                row.kind == ValueKind::Scalar
                    && row.path.0.first().is_some_and(|segment| segment == key)
            })
            .map(|row| row.source_expr.encode())
            .collect::<Vec<_>>();
        have.dedup();
        sim_assert_eq!(have: have, want: want.map(str::to_owned).to_vec(), "{key}");
    }
}
