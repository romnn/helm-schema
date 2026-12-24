use std::collections::{BTreeMap, BTreeSet};

use serde_yaml::Value as YamlValue;

/// Structural evidence extracted from the composed values.yaml in one parse.
#[derive(Debug, Default)]
pub(crate) struct ValuesRoots {
    /// The explicit top-level keys present in the composed values.yaml.
    ///
    /// These keys are structural evidence that the chart accepts the root
    /// value path, but they do not imply that any nested key should exist.
    pub(crate) top_level_paths: BTreeSet<helm_schema_core::ValuesPath>,
    /// Every explicit mapping-backed values path present in the composed
    /// values.yaml.
    ///
    /// This includes nested object keys such as `controller.kind` and
    /// `controller.admissionWebhooks.enabled`, which are structural evidence
    /// that the chart already ships a default at that path and therefore must
    /// not infer it as user-required later.
    pub(crate) explicit_paths: BTreeSet<String>,
    /// Literal string defaults keyed by their composed values path.
    ///
    /// These remain chart-authored facts rather than accepted-input facts:
    /// consumers use them only when a template explicitly evaluates the
    /// selected default as a program (for example, `tpl .Values.query .`).
    pub(crate) string_defaults: BTreeMap<String, String>,
    /// Coalesced chart defaults document, when the composed `values.yaml` is a mapping.
    pub(crate) defaults_document: Option<std::sync::Arc<serde_json::Value>>,
}

impl ValuesRoots {
    /// Takes `doc` for the defaults Helm coalesces.
    pub(crate) fn set_defaults(&mut self, doc: &YamlValue) {
        let mut defaults = yaml_to_json(doc);
        clean_default_nils(&mut defaults);
        self.defaults_document = Some(std::sync::Arc::new(defaults));
    }

    pub(crate) fn from_values_document(doc: &YamlValue) -> Self {
        let mut roots = Self::default();

        if let YamlValue::Mapping(mapping) = doc {
            roots.set_defaults(doc);
            for key in mapping.keys() {
                let Some(key) = key.as_str() else {
                    continue;
                };
                let key = key.trim();
                if key.is_empty() {
                    continue;
                }
                roots
                    .top_level_paths
                    .insert(helm_schema_core::ValuesPath::from_segments([
                        helm_schema_core::Segment::from(key),
                    ]));
            }
        }

        collect_values_facts(
            doc,
            &mut Vec::new(),
            &mut roots.explicit_paths,
            &mut roots.string_defaults,
        );
        roots
    }
}

fn collect_values_facts(
    value: &YamlValue,
    current_path: &mut Vec<String>,
    explicit_paths: &mut BTreeSet<String>,
    string_defaults: &mut BTreeMap<String, String>,
) {
    if !current_path.is_empty() {
        let path = helm_schema_core::join_value_path(&*current_path);
        explicit_paths.insert(path.clone());
        if let YamlValue::String(value) = value {
            string_defaults.insert(path, value.clone());
        }
    }

    let YamlValue::Mapping(mapping) = value else {
        return;
    };

    for (key, child) in mapping {
        let Some(key) = key.as_str() else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }

        current_path.push(key.to_string());
        collect_values_facts(child, current_path, explicit_paths, string_defaults);
        current_path.pop();
    }
}

fn yaml_to_json(value: &YamlValue) -> serde_json::Value {
    match value {
        YamlValue::Null => serde_json::Value::Null,
        YamlValue::Bool(flag) => serde_json::Value::Bool(*flag),
        YamlValue::Number(number) => number
            .as_i64()
            .map(serde_json::Value::from)
            .or_else(|| number.as_u64().map(serde_json::Value::from))
            .or_else(|| {
                number
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
            })
            .unwrap_or(serde_json::Value::Null),
        YamlValue::String(text) => serde_json::Value::String(text.clone()),
        YamlValue::Sequence(items) => {
            serde_json::Value::Array(items.iter().map(yaml_to_json).collect())
        }
        YamlValue::Mapping(mapping) => {
            let mut object = serde_json::Map::new();
            for (key, child) in mapping {
                if let Some(key) = key.as_str() {
                    object.insert(key.to_owned(), yaml_to_json(child));
                }
            }
            serde_json::Value::Object(object)
        }
        YamlValue::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

fn clean_default_nils(value: &mut serde_json::Value) {
    // Helm's cleanNilValues descends through mapping members and leaves sequences intact.
    if let serde_json::Value::Object(fields) = value {
        fields.retain(|_, member| {
            clean_default_nils(member);
            !member.is_null()
        });
    }
}

#[cfg(test)]
#[path = "tests/values_roots.rs"]
mod tests;
