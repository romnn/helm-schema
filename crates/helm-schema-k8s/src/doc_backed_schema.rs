use serde_json::Value;

use helm_schema_core::YamlPath;

use crate::kubernetes_openapi::resolve_ctx::{
    ResolveCtx, ResolvedSchemaLeaf, descend_schema_path_expanding_leaf_with_location,
};
use crate::lookup::source_bundle::{SourceBundleNode, bundle_source_definition};
use crate::lookup::{ProviderLookupResult, ProviderSchemaFragment, ProviderSchemaSource};
use crate::metadata_enrichment::{enrich_root_metadata_schema, enriched_metadata_schema};
use crate::schema_doc::SchemaDoc;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LocalSchemaLeaf {
    schema: Value,
    source_schema: Option<Value>,
    pointer: Option<String>,
    required_in_parent: bool,
}

impl LocalSchemaLeaf {
    fn from_resolved_leaf(leaf: ResolvedSchemaLeaf, keep_source: bool) -> Self {
        let ResolvedSchemaLeaf {
            location,
            source_schema,
            schema,
            required_in_parent,
        } = leaf;
        Self {
            schema,
            source_schema: keep_source.then_some(source_schema),
            pointer: keep_source.then(|| location.pointer().to_string()),
            required_in_parent,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn source_schema(&self) -> Option<&Value> {
        self.source_schema.as_ref()
    }

    #[must_use]
    pub(crate) fn pointer(&self) -> Option<&str> {
        self.pointer.as_deref()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_schema(self) -> Value {
        self.schema
    }
}

pub(crate) fn fragment_for_source_leaf(
    root: &SchemaDoc,
    source: Option<ProviderSchemaSource>,
    leaf: LocalSchemaLeaf,
) -> ProviderSchemaFragment {
    let LocalSchemaLeaf {
        schema,
        source_schema,
        pointer: _,
        required_in_parent,
    } = leaf;
    let mut fragment =
        ProviderSchemaFragment::new(schema).with_required_in_parent(required_in_parent);
    match (source, source_schema) {
        (Some(source), Some(source_schema)) => {
            let definition_schema = bundle_source_definition(
                source.filename(),
                source.pointer(),
                &source_schema,
                |current_location, reference| {
                    let pointer = reference.strip_prefix('#')?;
                    root.root().pointer(pointer).cloned().map(|schema| {
                        SourceBundleNode::new(&current_location.document, pointer, schema)
                    })
                },
            );
            fragment =
                fragment.with_source_definition_schema(source, source_schema, definition_schema);
        }
        (Some(source), None) => {
            fragment = fragment.with_source(source);
        }
        (None, _) => {}
    }
    fragment
}

pub(crate) fn lookup_root_metadata_path(
    root: &SchemaDoc,
    path: &YamlPath,
    source_for_leaf: impl FnOnce(&LocalSchemaLeaf) -> Option<ProviderSchemaSource>,
) -> ProviderLookupResult {
    let Some(leaf) = descend_schema_doc_with_root_metadata_source(root, &path.0) else {
        return ProviderLookupResult::PathUnresolved;
    };
    ProviderLookupResult::Found {
        schema: fragment_for_source_leaf(root, source_for_leaf(&leaf), leaf),
        resolved_k8s_version: None,
    }
}

#[tracing::instrument(skip_all, fields(path_len = path.len()))]
fn descend_schema_doc_with_root_metadata_source(
    root: &SchemaDoc,
    path: &[String],
) -> Option<LocalSchemaLeaf> {
    let Some(first_segment) = path.first() else {
        let enriched_root = SchemaDoc::new(enrich_root_metadata_schema(root.root().clone()));
        return descend_schema_doc_with_resolver(&enriched_root, enriched_root.root(), &[], false);
    };

    if first_segment != "metadata" {
        return descend_schema_doc_with_resolver(root, root.root(), path, true);
    }

    let metadata = enriched_metadata_schema(root.root());
    descend_schema_doc_with_resolver(root, &metadata, path.get(1..).unwrap_or_default(), false)
}

#[cfg(test)]
#[tracing::instrument(skip_all, fields(path_len = path.len()))]
pub(crate) fn descend_schema_path_expanding_leaf_with_source(
    root: &Value,
    path: &[String],
) -> Option<LocalSchemaLeaf> {
    let root_doc = SchemaDoc::new(root.clone());
    descend_schema_doc_with_resolver(&root_doc, root_doc.root(), path, true)
}

#[cfg(test)]
#[tracing::instrument(skip_all, fields(path_len = path.len()))]
pub(crate) fn descend_schema_path_expanding_leaf_with_root_metadata_source(
    root: &Value,
    path: &[String],
) -> Option<LocalSchemaLeaf> {
    let root_doc = SchemaDoc::new(root.clone());
    descend_schema_doc_with_root_metadata_source(&root_doc, path)
}

fn descend_schema_doc_with_resolver(
    root: &SchemaDoc,
    schema: &Value,
    path: &[String],
    keep_source: bool,
) -> Option<LocalSchemaLeaf> {
    const LOCAL_DOC: &str = "local";
    let mut ctx = ResolveCtx::new(|_| None, LOCAL_DOC.to_string(), root.clone());
    let leaf = descend_schema_path_expanding_leaf_with_location(&mut ctx, LOCAL_DOC, schema, path)?;
    Some(LocalSchemaLeaf::from_resolved_leaf(leaf, keep_source))
}
