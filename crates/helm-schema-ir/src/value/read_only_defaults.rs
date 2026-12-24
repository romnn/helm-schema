//! Chart default strings that are templates.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use helm_schema_core::ValuesPath;

use crate::analysis_db::{IrAnalysisDb, ParsedTemplateSource};

/// The chart default strings that hold a template action.
#[derive(Debug)]
pub(super) struct DefaultPrograms {
    defaults: Arc<serde_json::Value>,
    programs: BTreeMap<String, Rc<ParsedTemplateSource>>,
}

impl DefaultPrograms {
    pub(super) fn new(db: &IrAnalysisDb) -> Option<Self> {
        let defaults = db.chart_defaults()?;
        let mut programs = BTreeMap::new();
        visit_programs(Some(defaults), &mut |text| {
            programs
                .entry(text.to_owned())
                .or_insert_with(|| db.parsed_source(text, None, "gotpl"));
        });
        (!programs.is_empty()).then(|| Self {
            defaults: Arc::clone(defaults),
            programs,
        })
    }

    /// The programs among the chart defaults at and below `paths`.
    pub(super) fn under(&self, paths: &BTreeSet<ValuesPath>) -> Vec<Rc<ParsedTemplateSource>> {
        let mut found = BTreeMap::new();
        for path in paths {
            let mut region = Some(&*self.defaults);
            for segment in path.segments() {
                // Any member of a summarized collection may be the one printed.
                let Some(key) = segment.literal() else {
                    break;
                };
                region = region.and_then(|region| region.as_object()?.get(key));
            }
            visit_programs(region, &mut |text| {
                if let Some(program) = self.programs.get(text) {
                    found
                        .entry(text.to_owned())
                        .or_insert_with(|| Rc::clone(program));
                }
            });
        }
        found.into_values().collect()
    }
}

/// Visits every string and key in `region` that holds a template action.
fn visit_programs(region: Option<&serde_json::Value>, visit: &mut impl FnMut(&str)) {
    let mut pending = Vec::from_iter(region);
    while let Some(value) = pending.pop() {
        match value {
            serde_json::Value::String(text) if text.contains("{{") => visit(text),
            serde_json::Value::Array(items) => pending.extend(items),
            serde_json::Value::Object(fields) => {
                pending.extend(fields.values());
                fields
                    .keys()
                    .filter(|key| key.contains("{{"))
                    .for_each(|key| visit(key));
            }
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_) => {}
        }
    }
}
