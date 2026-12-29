//! Chart default strings that are templates which only read.
//!
//! A `tpl` program that Helm copied out of `.Values` writes only if one of the strings it was
//! copied from holds an action that writes. The chart's own defaults hold actions, and most of
//! them only read; this module says which, and states for an input region the domain
//! "every string and key holds no action, or is such a default".
//!
//! The claim survives every respelling of the program. Each of these defaults closes its own
//! actions, so text around it cannot extend them. An encoder (`toYaml`, `toJson`, `quote`,
//! indentation) only respells quotes, backslashes, control characters and line breaks: inside
//! an action that changes a constant or breaks the parse, which aborts the render.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use ahash::AHashMap;
use helm_schema_core::{ValuePattern, ValuesPath};

use super::namespace::{Namespace, NamespaceId};
use crate::analysis_db::{DefinitionInventory, IrAnalysisDb, ParsedTemplateSource};

/// The chart default strings that hold a template action.
#[derive(Debug)]
pub(super) struct DefaultPrograms {
    defaults: Arc<serde_json::Value>,
    programs: BTreeMap<String, Rc<ParsedTemplateSource>>,
    /// The programs that only read, by the templates they can include.
    read_only: RefCell<AHashMap<NamespaceId, Option<Rc<ReadOnlyDefaults>>>>,
    /// Every set of admitted programs handed out so far.
    sets: RefCell<Vec<Rc<ReadOnlyDefaults>>>,
}

/// The [`DefaultPrograms`] that only read in one template namespace.
#[derive(Debug)]
pub(super) struct ReadOnlyDefaults {
    defaults: Arc<serde_json::Value>,
    texts: BTreeSet<String>,
    regions: RefCell<AHashMap<ValuesPath, Option<Arc<ValuePattern>>>>,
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
            read_only: RefCell::default(),
            sets: RefCell::default(),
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

    /// The defaults that only read when `namespace` resolves their includes.
    pub(super) fn read_only(&self, namespace: &Namespace) -> Option<Rc<ReadOnlyDefaults>> {
        if let Some(known) = self.read_only.borrow().get(&namespace.id()) {
            return known.clone();
        }
        let texts: BTreeSet<String> = self
            .programs
            .iter()
            .filter(|(_, program)| only_reads(program, namespace))
            .map(|(text, _)| text.clone())
            .collect();
        let result = self.admitting(texts);
        self.read_only
            .borrow_mut()
            .insert(namespace.id(), result.clone());
        result
    }

    /// The defaults that only read in `namespace`, and those of `reading`, which a run against
    /// the call's own argument showed to write nothing.
    pub(super) fn read_only_with(
        &self,
        namespace: &Namespace,
        reading: &BTreeSet<String>,
    ) -> Option<Rc<ReadOnlyDefaults>> {
        let read_only = self.read_only(namespace);
        // One of them printed before another would run it against a context no run has seen.
        if !self
            .programs
            .values()
            .all(|program| super::write_footprint::keeps_the_root(&program.root))
        {
            return read_only;
        }
        let known = read_only.as_ref().map(|known| &known.texts);
        if reading
            .iter()
            .all(|text| known.is_some_and(|known| known.contains(text)))
        {
            return read_only;
        }
        self.admitting(
            known
                .into_iter()
                .flatten()
                .chain(reading)
                .cloned()
                .collect(),
        )
    }

    /// The defaults with one of `texts`; calls that agree on them share one result.
    fn admitting(&self, texts: BTreeSet<String>) -> Option<Rc<ReadOnlyDefaults>> {
        if texts.is_empty() {
            return None;
        }
        let mut sets = self.sets.borrow_mut();
        if let Some(known) = sets.iter().find(|known| known.texts == texts) {
            return Some(Rc::clone(known));
        }
        let admitted = Rc::new(ReadOnlyDefaults {
            defaults: Arc::clone(&self.defaults),
            texts,
            regions: RefCell::default(),
        });
        sets.push(Rc::clone(&admitted));
        Some(admitted)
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

fn only_reads(program: &ParsedTemplateSource, namespace: &Namespace) -> bool {
    closes_its_actions(program)
        && super::write_footprint::program_is_read_only(&program.root, namespace)
}

/// Whether text around `program` can neither extend its actions nor be changed by them.
pub(super) fn closes_its_actions(program: &ParsedTemplateSource) -> bool {
    program.declarations.is_empty()
        && program.error.is_none()
        && program.inventory == DefinitionInventory::Complete
}

impl ReadOnlyDefaults {
    /// The values at the literal `path` whose every string and key holds no template action or
    /// is a default of that region that only reads; `None` when the region has no such default,
    /// where [`ValuePattern::TemplateActionFree`] says the same.
    pub(super) fn region(&self, path: &ValuesPath) -> Option<Arc<ValuePattern>> {
        if let Some(known) = self.regions.borrow().get(path) {
            return known.clone();
        }
        let mut region = Some(&*self.defaults);
        for segment in path.segments() {
            region = segment
                .literal()
                .and_then(|key| region?.as_object()?.get(key));
        }
        let pattern = region
            .and_then(|region| self.pattern(&[region]))
            .map(Arc::new);
        self.regions
            .borrow_mut()
            .insert(path.clone(), pattern.clone());
        pattern
    }

    /// The pattern admitting every default among `values`, at the nesting they have there.
    fn pattern(&self, values: &[&serde_json::Value]) -> Option<ValuePattern> {
        let mut texts = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut items = Vec::new();
        let mut members = Vec::new();
        for value in values {
            match value {
                serde_json::Value::String(text) if self.texts.contains(text) => {
                    texts.insert(text.clone());
                }
                serde_json::Value::Array(array) => items.extend(array),
                serde_json::Value::Object(fields) => {
                    keys.extend(
                        fields
                            .keys()
                            .filter(|key| self.texts.contains(*key))
                            .cloned(),
                    );
                    members.extend(fields.values());
                }
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::String(_) => {}
            }
        }
        let mut arms = vec![ValuePattern::TemplateActionFree];
        if !texts.is_empty() {
            arms.push(ValuePattern::StringEnum(texts.into_iter().collect()));
        }
        if let Some(items) = (!items.is_empty()).then(|| self.pattern(&items)).flatten() {
            arms.push(ValuePattern::Array {
                prefix: Vec::new(),
                items: Some(Box::new(items)),
            });
        }
        let members = (!members.is_empty())
            .then(|| self.pattern(&members))
            .flatten();
        if members.is_some() || !keys.is_empty() {
            let mut key_arms = vec![ValuePattern::TemplateActionFree];
            if !keys.is_empty() {
                key_arms.push(ValuePattern::StringEnum(keys.into_iter().collect()));
            }
            arms.push(ValuePattern::Object {
                keys: Box::new(ValuePattern::AnyOf(key_arms)),
                values: Box::new(members.unwrap_or(ValuePattern::TemplateActionFree)),
            });
        }
        (arms.len() > 1).then_some(ValuePattern::AnyOf(arms))
    }
}

#[cfg(test)]
#[path = "../tests/read_only_defaults.rs"]
mod tests;
