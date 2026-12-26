use std::collections::BTreeMap;
use std::rc::Rc;

use helm_schema_ast::DefineIndex;

use crate::analysis_db::{IrAnalysisDb, ParsedDefines};
use crate::contract::ContractIr;

/// Initial non-values inputs supplied by the Helm render environment.
///
/// These inputs may decide control flow, but never become `.Values` schema
/// evidence themselves. Static root strings use path segments rather than a
/// dotted spelling so literal map keys containing dots remain unambiguous.
#[derive(Clone, Debug, Default)]
pub struct SymbolicPolicy {
    /// Chart-authored string defaults executed through `tpl`.
    pub chart_default_strings: BTreeMap<String, String>,
    /// Coalesced chart default values document, used only to choose between sound analysis
    /// strategies (for example falling back to widening instead of recording a subchart validity
    /// atom whose `ok` is unknown and whose `reach` holds on chart defaults).
    pub chart_defaults: Option<std::sync::Arc<serde_json::Value>>,
    /// Normalized Kubernetes version used by `.Capabilities.KubeVersion`.
    pub kubernetes_version: Option<String>,
    /// Answers `.Capabilities.APIVersions.Has`. Without it every answer stays open.
    pub api_versions: Option<ApiVersions>,
    /// Exact initial scalar strings beneath roots such as `.Chart`.
    pub static_root_strings: BTreeMap<Vec<String>, String>,
}

/// The API versions that a render finds in the target Kubernetes release.
#[derive(Clone)]
pub struct ApiVersions(std::sync::Arc<dyn helm_schema_core::CapabilityOracle>);

impl ApiVersions {
    /// Answers from what `release` serves.
    #[must_use]
    pub fn new(release: std::sync::Arc<dyn helm_schema_core::CapabilityOracle>) -> Self {
        Self(release)
    }

    /// Whether every render for the release finds `api`.
    pub(crate) fn certainly_has(&self, api: &str) -> bool {
        helm_schema_core::is_certainly_served(api, self.0.as_ref())
    }
}

impl std::fmt::Debug for ApiVersions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiVersions")
            .finish_non_exhaustive()
    }
}

/// One executable template in a shared chart render session.
#[derive(Clone, Copy, Debug)]
pub struct SymbolicTemplate<'a> {
    /// Template text whose expressions execute in the shared heap.
    pub source: &'a str,
    /// Helm's logical name, including the chart instance and `templates/` path.
    pub source_path: &'a str,
}

/// One chart instance in Helm's render graph (`pkg/engine/engine.go:544-590`).
#[derive(Clone, Debug)]
pub struct SymbolicChart {
    /// Helm's template namespace of the instance, including dependency aliases.
    pub namespace: String,
    /// The root-relative values path the instance's `.Values` is bound to.
    pub values_path: helm_schema_core::ValuesPath,
    /// The predicate under which this instance and all its ancestors are enabled.
    pub enabled: helm_schema_core::Predicate,
    /// Exact scalar strings beneath the instance's own root, such as `.Chart.Name`.
    pub static_root_strings: BTreeMap<Vec<String>, String>,
}

/// Contracts from one render graph.
#[derive(Debug, Default)]
pub struct GraphContracts {
    /// File contracts in the caller's source order.
    pub files: Vec<ContractIr>,
    /// Template-namespace failures and surviving setup of a graph with no executable files.
    pub startup: ContractIr,
}

/// Reusable state for generating symbolic IR across many templates that
/// share one [`DefineIndex`].
///
/// The context shares parsed helper programs and immutable analysis policy.
/// A single-source call creates a fresh heap, while a batch call shares one
/// heap across its templates in Helm execution order.
#[derive(Clone)]
pub struct SymbolicIrContext {
    analysis_db: Rc<IrAnalysisDb>,
}

impl SymbolicIrContext {
    /// Creates a reusable symbolic-analysis context for indexed chart sources.
    #[tracing::instrument(skip_all)]
    pub fn new(defines: &DefineIndex) -> Self {
        Self {
            analysis_db: Rc::new(IrAnalysisDb::new(defines)),
        }
    }

    /// Build a context that can execute chart-authored string defaults when
    /// a `tpl` call selects them. The strings are not general inference
    /// evidence; they are consulted only at that explicit execution boundary.
    #[must_use]
    pub fn with_chart_default_strings(
        defines: &DefineIndex,
        chart_default_strings: BTreeMap<String, String>,
    ) -> Self {
        Self::with_policy(
            defines,
            SymbolicPolicy {
                chart_default_strings,
                ..SymbolicPolicy::default()
            },
        )
    }

    /// Builds a context carrying initial render-policy inputs.
    #[must_use]
    pub fn with_policy(defines: &DefineIndex, policy: SymbolicPolicy) -> Self {
        Self {
            analysis_db: Rc::new(IrAnalysisDb::with_policy(defines, policy)),
        }
    }

    /// Builds a context over define programs parsed once for the chart tree.
    #[must_use]
    pub fn with_parsed_policy(defines: &ParsedDefines, policy: SymbolicPolicy) -> Self {
        Self {
            analysis_db: Rc::new(IrAnalysisDb::with_parsed_policy(defines, policy)),
        }
    }

    /// Generate the opaque contract graph without finalizing it.
    ///
    /// Callers that need to combine, scope, or otherwise transform chart-local
    /// contracts should use this method and derive schema facts with
    /// [`ContractIr::finalize`]. Inspection output can finalize the graph once
    /// and ask the resulting contract for its stable document.
    #[must_use]
    pub fn generate_contract_ir(&self, src: &str) -> ContractIr {
        self.generate_contract_ir_with_provenance(src, None)
    }

    /// Builds contract IR while attaching a logical template source path.
    #[must_use]
    pub fn generate_contract_ir_for_source(&self, src: &str, source_path: &str) -> ContractIr {
        self.generate_contract_ir_with_provenance(src, Some(source_path))
    }

    /// Executes chart templates in Helm order while preserving cross-file mutations.
    ///
    /// Results retain the input order.
    /// Every file gets fresh lexical bindings and a fresh `.Template` object.
    /// A render abort prevents the affected alternative from reaching later files.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn generate_contract_irs_for_sources(
        &self,
        sources: &[SymbolicTemplate<'_>],
    ) -> Vec<ContractIr> {
        self.generate_contract_irs_for_render_graph(sources, &[])
            .files
    }

    /// Executes every chart instance's templates in one heap and one Helm schedule, each file
    /// against its own instance's root (ADR 0072 §8).
    ///
    /// File results retain the source order.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn generate_contract_irs_for_render_graph(
        &self,
        sources: &[SymbolicTemplate<'_>],
        charts: &[SymbolicChart],
    ) -> GraphContracts {
        let mut file_chunks: Vec<Vec<ContractIr>> = sources.iter().map(|_| Vec::new()).collect();
        let mut startup_chunks: Vec<ContractIr> = Vec::new();
        let prepared = sources
            .iter()
            .map(|source| {
                self.analysis_db.parsed_source(
                    source.source,
                    Some(source.source_path),
                    source.source_path,
                )
            })
            .collect();
        crate::value::project_chart_documents(
            prepared,
            &self.analysis_db,
            charts,
            |index, program, execution| {
                let Some(index) = index else {
                    startup_chunks.push(crate::fragment_eval::project_execution_at_offset(
                        "",
                        None,
                        0,
                        &self.analysis_db,
                        execution,
                    ));
                    return;
                };
                let Some(source) = sources.get(index) else {
                    return;
                };
                let (source, path, offset) =
                    program.map_or((source.source, Some(source.source_path), 0), |program| {
                        (
                            program.source(),
                            program.source_path(),
                            program.body_offset(),
                        )
                    });
                let document = crate::fragment_eval::project_execution_at_offset(
                    source,
                    path,
                    offset,
                    &self.analysis_db,
                    execution,
                );
                if let Some(chunks) = file_chunks.get_mut(index) {
                    chunks.push(document);
                }
            },
        );
        let files = file_chunks.into_iter().map(merge_contract_chunks).collect();
        let startup = merge_contract_chunks(startup_chunks);
        GraphContracts { files, startup }
    }

    fn generate_contract_ir_with_provenance(
        &self,
        src: &str,
        source_path: Option<&str>,
    ) -> ContractIr {
        let parsed =
            self.analysis_db
                .parsed_source(src, source_path, source_path.unwrap_or("gotpl"));
        let mut chunks = Vec::new();
        crate::value::project_documents(
            vec![parsed],
            &self.analysis_db,
            |_, program, execution| {
                let (source, path, offset) = program.map_or((src, source_path, 0), |program| {
                    (
                        program.source(),
                        program.source_path(),
                        program.body_offset(),
                    )
                });
                let document = crate::fragment_eval::project_execution_at_offset(
                    source,
                    path,
                    offset,
                    &self.analysis_db,
                    execution,
                );
                chunks.push(document);
            },
        );
        merge_contract_chunks(chunks)
    }
}

fn merge_contract_chunks(mut chunks: Vec<ContractIr>) -> ContractIr {
    let mut iter = chunks.drain(..);
    let Some(mut first) = iter.next() else {
        return ContractIr::default();
    };
    let rest = iter.as_slice();
    if !rest.is_empty() {
        first.reserve_for_append(rest);
        for chunk in iter {
            first.append(chunk);
        }
    }
    first
}

#[cfg(test)]
#[path = "../tests/symbolic_context.rs"]
mod tests;
