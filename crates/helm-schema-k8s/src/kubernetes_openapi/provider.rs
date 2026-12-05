use std::path::{Path, PathBuf};
use std::sync::Arc;

use helm_schema_core::{ApiPresenceQuery, ResourceRef, YamlPath};
use serde_json::Value;

use crate::cache::{
    CacheEntry, LayoutCheckOutcome, LayoutChecker, NegativeCache, SourceDocCache,
    cache_root_has_legacy_layout, default_cache_dir, subdirs,
};
use crate::diagnostic::DiagnosticSink;
use crate::fetch::{HttpFetcher, UreqFetcher};
use crate::filename::candidate_filenames_for_resource;
use crate::lookup::source_bundle::{SourceBundleNode, bundle_source_definition};
use crate::lookup::{
    K8sSchemaProvider, ProviderLookupResult, ProviderOrigin, ProviderSchemaFragment,
    ProviderSchemaSource,
};
use crate::schema_doc::SchemaDoc;
use crate::source_cache::{
    CachedSchemaDocRequest, SchemaCachePolicy, SourceDocOutcome, allow_download_from_env,
    load_source_schema_doc, probe_source_schema_doc, source_url,
};

use super::capability_probe::{
    RELEASE_CATALOG, build_capability_probe, catalog_declarations, catalog_release,
};
use super::resolve_ctx::{ResolveCtx, descend_schema_path_expanding_leaf_with_location};
use super::version_chain::K8sVersionChain;
use crate::mirror_chain::{MirrorChain, SchemaSource};

const K8S_DEFAULT_BASE_URL: &str =
    "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/master";

/// In-memory doc cache key: `(source_id, version_dir, filename)`.
type MemKey = (String, String, String);

fn mem_key(source_id: &str, version: &str, filename: &str) -> MemKey {
    (
        source_id.to_string(),
        version.to_string(),
        filename.to_string(),
    )
}

/// Composer of fetch + cache + lookup primitives for upstream K8s
/// `OpenAPI` schemas. Carries a [`K8sVersionChain`] and a
/// mirror chain and walks the cross product version-first /
/// mirror-first: all configured sources are tried at one version
/// before falling back to the next version.
#[derive(Debug)]
pub struct KubernetesJsonSchemaProvider {
    /// Ordered Kubernetes releases consulted for each lookup.
    pub versions: K8sVersionChain,
    pub(crate) mirrors: MirrorChain,
    /// Root directory for versioned schema documents.
    pub cache_dir: PathBuf,
    /// Whether cache misses may fetch upstream documents.
    pub allow_download: bool,
    /// Whether successful upstream responses are read from and written to disk.
    pub use_cache: bool,
    fetcher: Arc<dyn HttpFetcher>,
    negative_cache: Arc<NegativeCache>,
    layout_checker: Arc<LayoutChecker>,
    diagnostic_sink: Option<DiagnosticSink>,

    mem: SourceDocCache<MemKey>,
}

struct LoadedK8sSchemaDoc {
    source: SchemaSource,
    version: String,
    filename: String,
    doc: SchemaDoc,
}

/// The release of the version chain that defines a resource, and what defines it there
/// ([`KubernetesJsonSchemaProvider::release_definition`]).
#[derive(Debug)]
pub struct ReleaseDefinition {
    /// The version-chain entry that answered: the primary or a fallback release.
    pub release: String,
    /// What defines the resource at that release.
    pub source: ReleaseSchemaSource,
}

/// What defines a resource at one release.
#[derive(Debug)]
pub enum ReleaseSchemaSource {
    /// The release's schema document, resolved at the resource root.
    Document(Box<ProviderSchemaFragment>),
    /// The release API catalog, whose named definitions declare the resource as their single
    /// root; the bundle holds no document for it.
    Catalog {
        /// The parsed `_definitions.json`.
        catalog: Arc<Value>,
        /// The declaring definitions, in catalog order; never empty.
        definitions: Vec<String>,
    },
}

impl KubernetesJsonSchemaProvider {
    /// Convenience for the single-version case (today's most common
    /// shape): one explicit version, default mirror, no fallback.
    pub fn new(version_dir: impl Into<String>) -> Self {
        Self::with_versions(K8sVersionChain::new(vec![version_dir.into()], None))
    }

    /// Creates a provider with an explicit ordered Kubernetes version policy.
    #[must_use]
    pub fn with_versions(versions: K8sVersionChain) -> Self {
        Self {
            versions,
            mirrors: MirrorChain::with_mirrors(K8S_DEFAULT_BASE_URL, Vec::new()),
            cache_dir: default_k8s_schema_cache_dir(),
            allow_download: allow_download_from_env(),
            use_cache: true,
            fetcher: Arc::new(UreqFetcher::new()),
            negative_cache: Arc::new(NegativeCache::new()),
            layout_checker: Arc::new(LayoutChecker::new()),
            diagnostic_sink: None,
            mem: SourceDocCache::new(),
        }
    }

    /// Overrides the on-disk schema cache root.
    #[must_use]
    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = dir.into();
        self
    }

    /// Enables or disables upstream downloads on cache miss.
    #[must_use]
    pub fn with_allow_download(mut self, allow: bool) -> Self {
        self.allow_download = allow;
        self
    }

    /// Enables or disables use of the persistent schema cache.
    #[must_use]
    pub fn with_use_cache(mut self, use_cache: bool) -> Self {
        self.use_cache = use_cache;
        self
    }

    /// Configures additional upstream mirrors after the default source.
    #[must_use]
    pub fn with_mirrors(mut self, mirrors: Vec<String>) -> Self {
        self.mirrors = MirrorChain::with_mirrors(K8S_DEFAULT_BASE_URL, mirrors);
        self
    }

    /// Replaces the HTTP transport, primarily for deterministic tests.
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Arc<dyn HttpFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// Shares an authoritative-not-found cache with other providers.
    #[must_use]
    pub fn with_negative_cache(mut self, negative_cache: Arc<NegativeCache>) -> Self {
        self.negative_cache = negative_cache;
        self
    }

    /// Shares cache-layout validation state with other providers.
    #[must_use]
    pub fn with_layout_checker(mut self, checker: Arc<LayoutChecker>) -> Self {
        self.layout_checker = checker;
        self
    }

    /// Emits committed lookup diagnostics into `sink`.
    #[must_use]
    pub fn with_diagnostic_sink(mut self, sink: DiagnosticSink) -> Self {
        self.diagnostic_sink = Some(sink);
        self
    }

    /// Provider-facing entry point: walk `(version, mirror)` and
    /// return the first source that owns the resource.
    #[tracing::instrument(skip_all, fields(kind = resource.kind.as_str(), api_version = resource.api_version.as_str()))]
    fn load_resource_doc(&self, resource: &ResourceRef) -> Option<LoadedK8sSchemaDoc> {
        let candidates = self.resource_doc_candidates(resource)?;
        self.versions
            .ordered()
            .iter()
            .find_map(|version| self.load_resource_doc_at(version, &candidates))
    }

    /// The upstream filenames that may hold `resource`'s document, or `None` when it names no
    /// upstream file or the cache layout cannot be read.
    fn resource_doc_candidates(&self, resource: &ResourceRef) -> Option<Vec<String>> {
        // Empty exactly when the apiVersion is missing or malformed: such a
        // resource names no upstream file.
        let candidates = candidate_filenames_for_resource(resource);
        if candidates.is_empty() {
            return None;
        }

        let layout = self.run_layout_check();
        if layout == LayoutCheckOutcome::ForwardIncompatible {
            return None;
        }
        Some(candidates)
    }

    /// The first `(filename, mirror)` of release `version` holding one of `candidates`.
    fn load_resource_doc_at(
        &self,
        version: &str,
        candidates: &[String],
    ) -> Option<LoadedK8sSchemaDoc> {
        for filename in candidates {
            for source in &self.mirrors.sources {
                if let Some(doc) = self.try_load_from_source(source, version, filename) {
                    return Some(LoadedK8sSchemaDoc {
                        source: source.clone(),
                        version: version.to_string(),
                        filename: filename.clone(),
                        doc,
                    });
                }
            }
        }
        None
    }

    /// Resolves `resource` in a fixed offline bundle, in version-chain order.
    ///
    /// At each release the resource's schema document answers first. When the bundle omits it,
    /// the release API catalog answers if it declares the resource as the single root of a
    /// definition (standalone bundles drop served kinds, the self-referencing
    /// `CustomResourceDefinition` above all, and a release kept only as its catalog drops them
    /// all). A provider with downloads enabled always returns `None`. A transient fetch failure
    /// could otherwise select an older release than a fully populated bundle would.
    ///
    /// Fallback releases answer schema lookup only (ADR 0032): this never feeds apiVersion
    /// inference or capability queries, which stay at the primary release.
    #[tracing::instrument(skip_all, fields(kind = resource.kind.as_str(), api_version = resource.api_version.as_str()))]
    #[must_use]
    pub fn release_definition(&self, resource: &ResourceRef) -> Option<ReleaseDefinition> {
        if self.allow_download {
            return None;
        }
        let candidates = self.resource_doc_candidates(resource)?;
        for version in self.versions.ordered() {
            if let Some(loaded) = self.load_resource_doc_at(version, &candidates) {
                // The first document answers, as in `lookup`; one whose root does not resolve
                // defines nothing.
                let (release, document) =
                    self.resolve_loaded_doc_path(loaded, &YamlPath::default());
                return Some(ReleaseDefinition {
                    release,
                    source: ReleaseSchemaSource::Document(Box::new(document?)),
                });
            }
            if let Some(declaration) = self.release_catalog_declaration(version, resource) {
                return Some(ReleaseDefinition {
                    release: version.clone(),
                    source: declaration,
                });
            }
        }
        None
    }

    /// The API catalog of the release `version` belongs to, from the first source that has it.
    #[must_use]
    pub fn release_catalog(&self, version: &str) -> Option<Arc<Value>> {
        let release = catalog_release(version);
        self.mirrors.sources.iter().find_map(|source| {
            match self.probe_at(source, release, RELEASE_CATALOG) {
                SourceDocOutcome::Found(catalog) => Some(catalog.shared()),
                SourceDocOutcome::AuthoritativelyAbsent | SourceDocOutcome::Uncertain => None,
            }
        })
    }

    /// The first source's API catalog of `version`'s release that declares `resource` as the
    /// single root of a definition.
    fn release_catalog_declaration(
        &self,
        version: &str,
        resource: &ResourceRef,
    ) -> Option<ReleaseSchemaSource> {
        let release = catalog_release(version);
        for source in &self.mirrors.sources {
            let SourceDocOutcome::Found(catalog) = self.probe_at(source, release, RELEASE_CATALOG)
            else {
                continue;
            };
            if let Some(definitions) = catalog_declarations(catalog.root(), resource)
                && !definitions.is_empty()
            {
                return Some(ReleaseSchemaSource::Catalog {
                    catalog: catalog.shared(),
                    definitions: definitions.into_iter().map(str::to_string).collect(),
                });
            }
        }
        None
    }

    fn doc_request<'a>(
        &'a self,
        source: &'a SchemaSource,
        version: &'a str,
        filename: &'a str,
    ) -> CachedSchemaDocRequest<'a> {
        CachedSchemaDocRequest {
            entry: CacheEntry::new(&self.cache_dir, &source.source_id, version, filename),
            url: source_url(&source.base_url, &format!("{version}/{filename}")),
            source_id: &source.source_id,
            cache_namespace: version,
            cache_key: filename,
            allow_download: self.allow_download,
            cache_policy: SchemaCachePolicy::Kubernetes {
                use_cache: self.use_cache,
            },
            fetcher: self.fetcher.as_ref(),
            negative_cache: &self.negative_cache,
            diagnostic_sink: self.diagnostic_sink.as_ref(),
        }
    }

    fn try_load_from_source(
        &self,
        source: &SchemaSource,
        version: &str,
        filename: &str,
    ) -> Option<SchemaDoc> {
        load_source_schema_doc(
            &self.doc_request(source, version, filename),
            &self.mem,
            mem_key(&source.source_id, version, filename),
        )
    }

    fn run_layout_check(&self) -> LayoutCheckOutcome {
        self.layout_checker.check_and_prepare(
            &self.cache_dir,
            self.diagnostic_sink.as_ref(),
            k8s_root_has_legacy_layout,
        )
    }

    #[tracing::instrument(skip_all, fields(kind = resource.kind.as_str(), api_version = resource.api_version.as_str(), path_len = path.0.len()))]
    fn schema_fragment_for_resource_path_uncached(
        &self,
        resource: &ResourceRef,
        path: &YamlPath,
    ) -> Option<(String, Option<ProviderSchemaFragment>)> {
        let loaded = self.load_resource_doc(resource)?;
        Some(self.resolve_loaded_doc_path(loaded, path))
    }

    /// The fragment at `path` of a loaded resource document, with the release it came from.
    fn resolve_loaded_doc_path(
        &self,
        loaded: LoadedK8sSchemaDoc,
        path: &YamlPath,
    ) -> (String, Option<ProviderSchemaFragment>) {
        let LoadedK8sSchemaDoc {
            source,
            version,
            filename,
            doc,
        } = loaded;
        let mut ctx = ResolveCtx::new(
            |next_filename| self.try_load_from_source(&source, &version, next_filename),
            filename.clone(),
            doc.clone(),
        );
        let schema_node = descend_schema_path_expanding_leaf_with_location(
            &mut ctx,
            &filename,
            doc.root(),
            &path.0,
        );
        let fragment = schema_node.map(|schema_node| {
            let source = ProviderSchemaSource::kubernetes_openapi(
                source.source_id.clone(),
                version.clone(),
                schema_node.location().filename(),
                schema_node.location().pointer(),
            );
            let definition_schema =
                bundled_definition_schema_for_source_leaf(&mut ctx, &schema_node);
            let super::resolve_ctx::ResolvedSchemaLeaf {
                location: _,
                source_schema,
                schema,
                required_in_parent,
            } = schema_node;
            ProviderSchemaFragment::new(schema)
                .with_required_in_parent(required_in_parent)
                .with_source_definition_schema(source, source_schema, definition_schema)
        });
        (version, fragment)
    }

    /// Single-probe upstream-first lookup with tri-state outcome. The
    /// per-outcome semantics — the heart of the capability oracle's
    /// offline-safety contract — live on
    /// [`crate::source_cache::SourceDocOutcome`], which this probe
    /// shares with resource lookup.
    fn probe_at(&self, source: &SchemaSource, version: &str, filename: &str) -> SourceDocOutcome {
        probe_source_schema_doc(
            &self.doc_request(source, version, filename),
            &self.mem,
            mem_key(&source.source_id, version, filename),
        )
    }

    /// Decides a probe whose document every source reported missing from the release API
    /// catalog of each source: a kind that readable catalogs all omit is absent. A declared kind
    /// stays uncertain, since declaration does not prove the kind is served, and so does a miss
    /// without a readable catalog.
    fn release_catalog_omits(&self, version: &str, probe: &ResourceRef) -> Option<bool> {
        let release = catalog_release(version);
        let mut uncertain = false;
        let mut omitted = false;
        for source in &self.mirrors.sources {
            match self.probe_at(source, release, RELEASE_CATALOG) {
                SourceDocOutcome::Found(catalog) => {
                    if !catalog_declarations(catalog.root(), probe)?.is_empty() {
                        return None;
                    }
                    omitted = true;
                }
                SourceDocOutcome::Uncertain => uncertain = true,
                SourceDocOutcome::AuthoritativelyAbsent => {}
            }
        }
        (omitted && !uncertain).then_some(false)
    }
}

fn bundled_definition_schema_for_source_leaf<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    schema_leaf: &super::resolve_ctx::ResolvedSchemaLeaf,
) -> Value {
    let source_schema = schema_leaf.source_schema();
    bundle_source_definition(
        schema_leaf.location().filename(),
        schema_leaf.location().pointer(),
        source_schema,
        |current_location, reference| {
            ctx.resolve_ref(&current_location.document, reference)
                .map(|target| {
                    let filename = target.location().filename().to_string();
                    let pointer = target.location().pointer().to_string();
                    SourceBundleNode::new(filename, pointer, target.into_schema())
                })
        },
    )
}

impl K8sSchemaProvider for KubernetesJsonSchemaProvider {
    fn origin(&self) -> ProviderOrigin {
        ProviderOrigin::KubernetesOpenApi
    }

    #[tracing::instrument(skip_all, fields(kind = resource.kind.as_str(), api_version = resource.api_version.as_str(), path_len = path.0.len()))]
    fn lookup(&self, resource: &ResourceRef, path: &YamlPath) -> ProviderLookupResult {
        if self.run_layout_check() == LayoutCheckOutcome::ForwardIncompatible {
            return ProviderLookupResult::NotOwned;
        }
        let Some((resolved_k8s_version, schema)) =
            self.schema_fragment_for_resource_path_uncached(resource, path)
        else {
            return ProviderLookupResult::NotOwned;
        };
        let Some(schema) = schema else {
            return ProviderLookupResult::PathUnresolved;
        };
        let primary = self
            .versions
            .primary()
            .unwrap_or(&resolved_k8s_version)
            .to_string();
        ProviderLookupResult::Found {
            schema,
            resolved_k8s_version: if primary == resolved_k8s_version {
                None
            } else {
                Some(resolved_k8s_version)
            },
        }
    }

    fn primary_k8s_version(&self) -> Option<&str> {
        self.versions.primary()
    }

    fn k8s_version_chain(&self) -> Option<Vec<String>> {
        Some(self.versions.ordered().to_vec())
    }

    /// Scan the cache for K8s versions that hold this resource's file
    /// in any CONFIGURED source namespace. Used by the chain layer to
    /// populate `Diagnostic::MissingSchema.available_in_cache_versions`
    /// when the configured chain didn't resolve the resource.
    ///
    /// Stale `<source_id>` dirs left on disk from removed mirrors are
    /// skipped: only currently-configured sources may surface
    /// inference / hint signals.
    ///
    /// Returns a sorted+deduped list of `version_dir` strings.
    fn cache_versions_holding(&self, resource: &ResourceRef) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if resource.api_version.trim().is_empty() {
            return out;
        }
        let candidates = candidate_filenames_for_resource(resource);
        let configured_versions: std::collections::HashSet<String> =
            self.versions.ordered().iter().cloned().collect();
        let configured_source_ids = self.mirrors.source_ids();
        for (source_id, source_path) in subdirs(&self.cache_dir) {
            if !configured_source_ids.contains(&source_id) {
                continue;
            }
            for (version_name, version_path) in subdirs(&source_path) {
                if configured_versions.contains(&version_name) {
                    // Configured versions were already probed — skip them.
                    continue;
                }
                for filename in &candidates {
                    if version_path.join(filename).exists() {
                        out.push(version_name.clone());
                        break;
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    #[tracing::instrument(skip_all)]
    fn resource_is_served_at_primary_version(&self, resource: &ResourceRef) -> Option<bool> {
        let ResourceRef {
            api_version,
            kind,
            kind_candidates,
            api_version_candidates,
            api_version_branches,
            capability_guards,
            kind_branches,
            kind_selector,
        } = resource;
        if api_version.is_empty()
            || kind.is_empty()
            || !api_version_candidates.is_empty()
            || !kind_candidates.is_empty()
            || !api_version_branches.is_empty()
            || !capability_guards.is_empty()
            || !kind_branches.is_empty()
            || kind_selector.is_some()
        {
            return None;
        }
        self.capability_has_query_at_primary_version(&ApiPresenceQuery::Resource {
            api_version: api_version.clone(),
            kind: kind.clone(),
        })
    }

    /// Authoritative answer to `.Capabilities.APIVersions.Has "api"`
    /// against the primary K8s version. Upstream-first: probes the
    /// local cache, falling back to a real fetch if the file is
    /// absent and downloads are enabled.
    ///
    /// `api` is the literal Helm argument: `group/version` or
    /// `group/version/Kind` or `version` (core API).
    ///
    /// Returns:
    ///   - `Some(true)` — the probe's document was positively found
    ///     (in-mem cache hit, disk cache hit, or successful upstream
    ///     fetch). A release catalog declaration never yields `Some(true)`.
    ///   - `Some(false)` — probe is authoritatively absent: every
    ///     source reported its document "not found" (including
    ///     negative-cache hits from a prior online run, which represent a
    ///     confirmed past 404) AND the release's API catalog has no
    ///     single-root definition of the kind. Bundles omit documents for
    ///     some served kinds (the standalone bundles drop the
    ///     self-referencing `CustomResourceDefinition`), so a miss alone
    ///     proves nothing.
    ///   - `None` — uncertain. We can't reach a conclusion either way:
    ///     no primary version configured, unknown probe target (no
    ///     canonical kind for this 2-part api version), downloads
    ///     disabled with the probe absent from both the local cache
    ///     AND the negative cache (offline + the probe was never
    ///     previously attempted), a network error during fetch, or a
    ///     document miss whose release catalog declares the kind or is
    ///     unreadable.
    ///
    /// The branch selector treats `None` as "potentially live" so
    /// uncertainty never silently drops a branch — the cache
    /// completeness of a partial offline run doesn't get to vote on
    /// what the chart would emit.
    fn capability_has_query_at_primary_version(&self, query: &ApiPresenceQuery) -> Option<bool> {
        let primary = self.versions.primary()?;
        let probe = build_capability_probe(query)?;
        let candidates = candidate_filenames_for_resource(&probe);
        // Aggregate the outcome across (source × filename) pairs.
        // Found-ness short-circuits to `Some(true)`. Without that, the
        // worst case across all probes decides — any uncertain probe
        // beats an authoritative absent, since one source might have
        // it even if the other authoritatively doesn't.
        let mut uncertain = false;
        for filename in &candidates {
            for source in &self.mirrors.sources {
                match self.probe_at(source, primary, filename) {
                    SourceDocOutcome::Found(_) => return Some(true),
                    SourceDocOutcome::Uncertain => uncertain = true,
                    SourceDocOutcome::AuthoritativelyAbsent => {}
                }
            }
        }
        if uncertain {
            return None;
        }
        self.release_catalog_omits(primary, &probe)
    }
}

/// True if the cache root contains a "legacy" K8s layout (i.e. version
/// dirs sitting directly under the root, no `<source_id>` layer).
fn k8s_root_has_legacy_layout(root: &Path) -> bool {
    // A directory named like `v1.35.0` (legacy) vs a per-source dir
    // (`default`, `<hash>`). The legacy layout puts version dirs at
    // the top.
    cache_root_has_legacy_layout(root, looks_like_k8s_version_dir)
}

fn looks_like_k8s_version_dir(name: &str) -> bool {
    let s = name.trim_start_matches('v');
    let mut parts = s.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    major.chars().all(|c| c.is_ascii_digit()) && minor.chars().all(|c| c.is_ascii_digit())
}

fn default_k8s_schema_cache_dir() -> PathBuf {
    default_cache_dir("HELM_SCHEMA_K8S_SCHEMA_CACHE", "kubernetes-json-schema")
}
