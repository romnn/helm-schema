use std::collections::BTreeMap;

use super::{ExecutedSite, ExecutedText, Exit, ObservationId};

pub(crate) enum Observation<'a> {
    Text(&'a ExecutedText),
    Value(&'a ExecutedSite),
}

impl Observation<'_> {
    pub(crate) fn provenance(
        &self,
        source_path: Option<&str>,
        source_offset: usize,
    ) -> Option<crate::ContractProvenance> {
        let (path, span, helper) = match self {
            Self::Text(site) => (site.source_path()?, site.span(), site.helper.as_deref()),
            Self::Value(site) => (site.source_path()?, site.span(), site.helper.as_deref()),
        };
        let offset = helper.map_or_else(
            || {
                if Some(path) == source_path {
                    source_offset
                } else {
                    0
                }
            },
            |helper| helper.body_offset,
        );
        let mut chain = Vec::new();
        let mut frame = helper;
        while let Some(call) = frame {
            chain.push(call.name.clone());
            frame = call.caller.as_deref();
        }
        chain.reverse();
        Some(crate::ContractProvenance::new(
            path,
            helm_schema_core::SourceSpan::new(
                span.start.checked_add(offset)?,
                span.end.checked_add(offset)?,
            ),
            chain,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
enum SiteLocation {
    Text { exit: usize, record: usize },
    Value { exit: usize, record: usize },
}

impl SiteLocation {
    fn resolve(self, exits: &[Exit]) -> Option<Observation<'_>> {
        match self {
            Self::Text { exit, record } => exits
                .get(exit)?
                .state
                .text_sites
                .get(record)
                .map(Observation::Text),
            Self::Value { exit, record } => exits
                .get(exit)?
                .state
                .sites
                .get(record)
                .map(Observation::Value),
        }
    }
}

// Equal occurrence identities retain every guarded record from the sealed histories.
#[derive(Debug, Default)]
pub(super) struct SiteIndex {
    observations: BTreeMap<ObservationId, Vec<SiteLocation>>,
}

impl SiteIndex {
    pub(super) fn new(exits: &[Exit]) -> Self {
        let mut index = Self::default();
        let mut seen_text = ahash::AHashSet::new();
        let mut seen_values = ahash::AHashSet::new();
        for (exit, execution) in exits.iter().enumerate() {
            for (record, site) in execution.state.text_sites.iter().enumerate() {
                if !seen_text.insert(std::ptr::from_ref(site)) {
                    continue;
                }
                let ExecutedText {
                    program,
                    coverage_exact: _,
                    rendered_unchanged: _,
                    ordinal,
                    bytes: _,
                    span,
                    source_path: _,
                    helper: _,
                    condition: _,
                } = site;
                index
                    .observations
                    .entry(ObservationId {
                        program: *program,
                        ordinal: *ordinal,
                        span: *span,
                    })
                    .or_default()
                    .push(SiteLocation::Text { exit, record });
            }
            for (record, site) in execution.state.sites.iter().enumerate() {
                if !seen_values.insert(std::ptr::from_ref(site)) {
                    continue;
                }
                let ExecutedSite {
                    program,
                    coverage_exact: _,
                    rendered_unchanged: _,
                    ordinal,
                    span,
                    source_path: _,
                    helper: _,
                    condition: _,
                    value: _,
                    consumption_binder: _,
                    plain_scalar_placement: _,
                    rendered: _,
                } = site;
                index
                    .observations
                    .entry(ObservationId {
                        program: *program,
                        ordinal: *ordinal,
                        span: *span,
                    })
                    .or_default()
                    .push(SiteLocation::Value { exit, record });
            }
        }
        index
    }

    pub(super) fn observations<'a>(
        &self,
        exits: &'a [Exit],
        id: ObservationId,
    ) -> impl Iterator<Item = Observation<'a>> {
        self.observations
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(move |location| location.resolve(exits))
    }
}

#[cfg(test)]
#[path = "../tests/runtime_site_index.rs"]
mod tests;
