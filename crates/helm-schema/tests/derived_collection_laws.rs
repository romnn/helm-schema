//! Laws of derived collections: a member read out of a map or list that a template function built
//! keeps its guard, its input path and the placement of every later field.
//!
//! The charts and their verdict table are `tests/fixtures/derived_collections`. Every expectation is
//! Helm 4.2.3's verdict with the strict Kubernetes v1.29 bundle, as `cell_matrix` reproduces it over
//! the same `cells.tsv`: a document is accepted exactly when Helm renders it and every rendered
//! resource validates.

use std::path::PathBuf;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use test_util::helm_values::{ValuesOptions, coalesce_chart_values};
use test_util::prelude::sim_assert_eq;
use vfs::{PhysicalFS, VfsPath};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/derived_collections")
}

fn schema(law: &str) -> eyre::Result<serde_json::Value> {
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let chart = root().join("charts").join(law);
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: VfsPath::new(PhysicalFS::new(chart)).into(),
        include_tests: false,
        include_subchart_values: false,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            declared_types: DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    Ok(session.into_generated_schema()?.schema)
}

/// Compares the schema's verdict on every cell of `law` with Helm's.
///
/// `open` names the cells the schema still accepts although Helm or Kubernetes rejects them; each
/// must stay accepted, so that closing one updates its law.
fn check(law: &str, open: &[&str]) -> eyre::Result<()> {
    let schema = schema(law)?;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    let cells = std::fs::read_to_string(root().join("cells.tsv")).wrap_err("read cells")?;
    let mut have = Vec::new();
    let mut want = Vec::new();
    for line in cells.lines().skip(1) {
        let mut columns = line.split('\t');
        let id = columns.next().ok_or_eyre("missing cell id")?;
        let Some((chart, case)) = id.split_once('.') else {
            eyre::bail!("malformed cell id {id}");
        };
        if chart != law {
            continue;
        }
        let values = columns.nth(1).ok_or_eyre("missing values")?;
        let expected = columns.nth(1).ok_or_eyre("missing expectation")?;
        let overrides = ValuesOptions {
            json_values: vec![values.to_owned()],
            ..ValuesOptions::default()
        }
        .merge_values()?;
        let instance = coalesce_chart_values(&root().join("charts").join(law), overrides)?;
        have.push((case.to_owned(), validator.is_valid(&instance)));
        want.push((
            case.to_owned(),
            expected == "helm_class=pass k8s=valid" || open.contains(&case),
        ));
    }
    eyre::ensure!(!have.is_empty(), "no cells for {law}");
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn index_guarded() -> eyre::Result<()> {
    check("index-guarded", &[])
}

#[test]
fn index_missing_is_nil() -> eyre::Result<()> {
    check("index-missing-is-nil", &["unknown-key-tty-bad"])
}

#[test]
fn index_input_members() -> eyre::Result<()> {
    check("index-input-members", &[])
}

#[test]
fn index_nested_symbolic() -> eyre::Result<()> {
    check("index-nested-symbolic", &["outer-missing"])
}

#[test]
fn index_written_map() -> eyre::Result<()> {
    check("index-written-map", &[])
}

#[test]
fn get_symbolic() -> eyre::Result<()> {
    check("get-symbolic", &[])
}

#[test]
fn omit_conditional() -> eyre::Result<()> {
    check("omit-conditional", &[])
}

#[test]
fn omit_chain() -> eyre::Result<()> {
    check("omit-chain", &[])
}

#[test]
fn omit_capability() -> eyre::Result<()> {
    check("omit-capability", &[])
}

#[test]
fn serialized_text_is_truthy() -> eyre::Result<()> {
    check("serialized-text-is-truthy", &["picked-bad"])
}

#[test]
fn appended_names() -> eyre::Result<()> {
    check(
        "appended-names",
        &["one-tty-bad", "all-tty-bad", "name-number"],
    )
}

#[test]
fn range_copied_map() -> eyre::Result<()> {
    check(
        "range-copied-map",
        &[
            "replicas-bad",
            "tty-bad",
            "host-bad",
            "one-tty-bad",
            "breaking-key",
        ],
    )
}

#[test]
fn range_merged_map() -> eyre::Result<()> {
    check(
        "range-merged-map",
        &["both-tty-bad", "collision-tty-bad", "breaking-key"],
    )
}

#[test]
fn range_merged_demand() -> eyre::Result<()> {
    check("range-merged-demand", &["g-bad", "l-bad", "l-bad-shadows"])
}

#[test]
fn index_first_item() -> eyre::Result<()> {
    check(
        "index-first-item",
        &["tty-bad", "host-bad", "tty-bad-custom", "number"],
    )
}

#[test]
fn index_first_item_quoted() -> eyre::Result<()> {
    check(
        "index-first-item-quoted",
        &["tty-bad", "host-bad", "tty-bad-custom", "null-item-tty-bad"],
    )
}

#[test]
fn index_key_choice() -> eyre::Result<()> {
    check("index-key-choice", &[])
}

#[test]
fn index_string_map() -> eyre::Result<()> {
    check("index-string-map", &[])
}

#[test]
fn overwrite_with_nil() -> eyre::Result<()> {
    check("overwrite-with-nil", &["tty-bad", "host-bad"])
}

#[test]
fn merge_skips_nil() -> eyre::Result<()> {
    check("merge-skips-nil", &["tty-bad", "host-bad"])
}

#[test]
fn omit_receiver_choice() -> eyre::Result<()> {
    check("omit-receiver-choice", &[])
}

#[test]
fn omit_shares_nested() -> eyre::Result<()> {
    check("omit-shares-nested", &[])
}

#[test]
fn list_edit_order() -> eyre::Result<()> {
    check(
        "list-edit-order",
        &["tty-bad", "host-bad", "w-bad-first", "name-bad-first"],
    )
}

#[test]
fn omit_after_write() -> eyre::Result<()> {
    check("omit-after-write", &["a-bad-copied", "requests-bad-copied"])
}

#[test]
fn omit_other_source() -> eyre::Result<()> {
    check("omit-other-source", &[])
}

#[test]
fn omit_whole_object_limit() -> eyre::Result<()> {
    check("omit-whole-object-limit", &["none-left"])
}

#[test]
fn omit_whole_object_limit_by_capability() -> eyre::Result<()> {
    check("omit-whole-object-limit-by-capability", &["unknown-field"])
}

#[test]
fn omit_whole_object_choice() -> eyre::Result<()> {
    check("omit-whole-object-choice", &[])
}

#[test]
fn default_of_merged_labels() -> eyre::Result<()> {
    check("default-of-merged-labels", &["app-number", "common-number"])
}
