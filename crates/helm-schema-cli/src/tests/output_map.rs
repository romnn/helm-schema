use std::{collections::BTreeMap, fs};

use clap::Parser as _;
use color_eyre::eyre;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

use super::{Cli, HELM_MAX_CHART_FILE_BYTES, write_generated_schema};

#[test]
fn explicit_map_covers_every_short_key_even_when_the_schema_is_oversized() -> eyre::Result<()> {
    let scratch = ScratchDir::new("complete-map")?;
    let output = scratch.path().join("schema.json");
    let map = scratch.path().join("map.json");
    let mut cli = Cli::try_parse_from(["helm-schema", "chart"])?;
    cli.output.output = Some(output.clone());
    cli.output.defs_map = Some(map.clone());
    let rule = json!({"const":"x".repeat(HELM_MAX_CHART_FILE_BYTES/2)});
    let original = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{"portNumber":{"type":"integer"},"regionName":{"type":"string"}},
        "properties":{
            "port":{"$ref":"#/definitions/portNumber"},
            "region":{"$ref":"#/definitions/regionName"},
            "left":rule,"right":rule
        }
    });
    write_generated_schema(cli.output, &original, cli.diag.diag_format)?;
    let names: BTreeMap<String, String> = serde_json::from_slice(&fs::read(map)?)?;
    let mut schema: Value = serde_json::from_slice(&fs::read(output)?)?;
    sim_assert_eq!(have: names.len(), want: 2);
    helm_schema_json_schema_minify::rename_definitions(&mut schema, &names);
    sim_assert_eq!(have: schema, want: original);
    Ok(())
}
