//! `kind: List` envelopes, as in the per-replica templates of the vendored alertmanager.
//!
//! No Kubernetes release publishes a schema for `List`, and none is missed: the envelope only
//! holds other resources. That their fields keep their types is judged by Helm in
//! `resources_in_a_list_keep_their_types` of helm-schema's `template_behavior.rs`.

use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use helm_schema_ast::DefineIndex;
use helm_schema_ir::SymbolicIrContext;
use helm_schema_k8s::{Chain, Diagnostic, DiagnosticSink, KubernetesJsonSchemaProvider};

#[test]
fn a_list_envelope_is_no_missing_schema() {
    let template = indoc! {"
        apiVersion: v1
        kind: List
        items:
          - apiVersion: networking.k8s.io/v1
            kind: Ingress
            metadata:
              name: ingress
            spec:
              ingressClassName: {{ .Values.class }}
          - apiVersion: example.com/v1
            kind: Widget
            metadata:
              name: widget
            spec:
              size: {{ .Values.size }}
    "};
    let index = DefineIndex::new();
    let ir = SymbolicIrContext::new(&index).generate_contract_ir(template);
    let diagnostics = DiagnosticSink::new();
    let kubernetes = KubernetesJsonSchemaProvider::new("v1.29.0-standalone-strict")
        .with_cache_dir(
            test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
        )
        .with_allow_download(false);
    let chain = Chain::new(vec![Box::new(kubernetes)]).with_diagnostic_sink(diagnostics.clone());
    let _ = helm_schema_test_support::generate::values_schema(
        ir,
        &chain,
        Some("{class: a, size: 1}\n"),
    );

    let snapshot = diagnostics.snapshot();
    let mut missing = snapshot
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            Diagnostic::MissingSchema { kind, .. } => Some(kind.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    missing.dedup();
    // The unknown kind beside it shows that a missing schema is reported.
    sim_assert_eq!(have: missing, want: vec!["Widget"], "{snapshot:?}");
}
