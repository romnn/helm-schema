use std::collections::BTreeSet;

use helm_schema_ast::DefineIndex;
use helm_schema_core::Predicate;
use helm_schema_ir::{
    ApiVersions, ContractIr, DependencyValuesRoot, ParsedDefines, SymbolicIrContext, SymbolicPolicy,
};
use helm_schema_k8s::LocalSchemaUniverse;

use super::local_crd_projection::collect_static_crd_universe;
use super::manifest_contract::{
    ManifestContractAnalysis, activation_predicate, collect_manifest_contract_for_charts,
    helm_enabled_guard_sets,
};
use super::values_seed::seed_top_level_values_yaml_keys;
use crate::chart;
use crate::error::EngineResult;
use crate::values_roots::ValuesRoots;

/// Contract and auxiliary signals collected from a chart tree.
pub(crate) struct ChartAnalysis {
    pub(crate) contract: ContractIr,
    pub(crate) local_schema_universe: LocalSchemaUniverse,
    pub(crate) shadowed_input_paths: BTreeSet<String>,
}

/// The Kubernetes release a chart is analyzed for.
pub(crate) struct KubernetesRelease {
    pub(crate) version: String,
    pub(crate) api_versions: ApiVersions,
}

#[tracing::instrument(skip_all)]
pub(crate) fn analyze_charts(
    charts: &[chart::ChartContext],
    defines: &DefineIndex,
    values_roots: &ValuesRoots,
    release: Option<KubernetesRelease>,
) -> EngineResult<ChartAnalysis> {
    let parsed_defines = ParsedDefines::new(defines);
    let (kubernetes_version, api_versions) = release
        .map(|release| (release.version, release.api_versions))
        .unzip();
    let mut local_schema_universe = collect_static_crd_universe(charts)?;
    let dependency_global_ownership = chart::build_dependency_global_ownership(charts)?;
    // One Helm render over every chart instance: chart-authored strings and `.Chart` metadata
    // are keyed by root-relative paths and instance roots.
    let symbolic_context = SymbolicIrContext::with_parsed_policy(
        &parsed_defines,
        SymbolicPolicy {
            chart_default_strings: values_roots.string_defaults.clone(),
            chart_defaults: values_roots.defaults_document.clone(),
            kubernetes_version,
            api_versions,
            static_root_strings: std::collections::BTreeMap::new(),
        },
    );
    let ManifestContractAnalysis {
        mut contract,
        local_resource_schemas,
    } = collect_manifest_contract_for_charts(charts, &symbolic_context)?;
    for resource_schema in local_resource_schemas {
        local_schema_universe.insert_resource_schema(resource_schema);
    }

    // Helm coalesces a values table for EVERY loaded dependency instance,
    // however deeply nested, aliased, or empty its defaults, and validates it
    // against that dependency's own schema.
    let dependency_roots = dependency_values_roots(charts, &mut contract)?;
    seed_top_level_values_yaml_keys(&mut contract, values_roots, &dependency_roots);
    for root in dependency_roots {
        contract.push_dependency_values_root(root);
    }

    Ok(ChartAnalysis {
        contract,
        local_schema_universe,
        shadowed_input_paths: dependency_global_ownership.shadowed_input_paths,
    })
}

/// Every dependency chart instance's values root, with the chart-tree facts
/// Helm's `type mismatch` assertions depend on.
///
/// A parent with surviving dependency metadata merges its defaults with all its active
/// dependencies' tables, including vendored charts absent from the metadata.
fn dependency_values_roots(
    charts: &[chart::ChartContext],
    contract: &mut ContractIr,
) -> EngineResult<Vec<DependencyValuesRoot>> {
    let own_values = charts
        .iter()
        .map(|chart| Ok((chart.values_prefix.as_slice(), chart.files.defaults()?)))
        .collect::<EngineResult<std::collections::BTreeMap<_, _>>>()?;
    let by_prefix = charts
        .iter()
        .map(|chart| (chart.values_prefix.as_slice(), chart))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut roots = Vec::new();
    for chart in charts {
        let Some((key, parent_prefix)) = chart.values_prefix.split_last() else {
            continue;
        };
        let active = helm_enabled_guard_sets(&chart.dependency_activation_chain);
        let declared = own_values
            .get(parent_prefix)
            .and_then(|value| value.as_mapping())
            .and_then(|mapping| mapping.get(key.as_str()));
        if let Some(parent) = by_prefix.get(parent_prefix)
            && !parent.declared_dependency_activation.is_empty()
            && declared.is_some_and(|value| {
                !value.is_mapping() && !matches!(value, serde_yaml::Value::Tagged(_))
            })
        {
            let child_active = activation_predicate(active.clone());
            let import_active = Predicate::Or(
                parent
                    .declared_dependency_activation
                    .iter()
                    .map(|declaration| {
                        activation_predicate(helm_enabled_guard_sets(std::slice::from_ref(
                            declaration,
                        )))
                    })
                    .collect(),
            );
            let abort = if child_active.exactly_implies(&import_active) {
                child_active
            } else {
                Predicate::all(vec![child_active, import_active]).normalize_boolean()
            };
            contract.add_terminal_fail_condition(abort);
        }
        // The pre-pruning pass keys nested dependencies by chart name; only
        // the analyzed chart's own dependencies carry their aliases there.
        let asserted_before_pruning = (2..=chart.values_prefix.len()).all(|depth| {
            chart.values_prefix.get(..depth).is_some_and(|prefix| {
                by_prefix.get(prefix).is_some_and(|edge| {
                    edge.static_root_strings
                        .get(&["Chart".to_string(), "Name".to_string()][..])
                        == prefix.last()
                })
            })
        });
        roots.push(DependencyValuesRoot {
            path: helm_schema_core::ValuesPath::from_segments(
                chart
                    .values_prefix
                    .iter()
                    .cloned()
                    .map(helm_schema_core::Segment::from),
            ),
            active,
            asserted_before_pruning,
            declared_by_parent: declared.is_some(),
        });
    }
    Ok(roots)
}
