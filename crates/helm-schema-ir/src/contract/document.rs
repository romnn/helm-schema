use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ContractUse;
use crate::contract_normalization::canonicalize_contract_uses;

mod shared;
use shared::SharedDocument;

const FLAT_VERSION: u32 = 3;

/// Versioned serialized contract document for stable inspection and tooling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractDocument {
    /// Serialized contract format version.
    pub version: u32,
    /// Canonical contract uses carried by the document.
    pub uses: Vec<ContractUse>,
}

impl ContractDocument {
    /// Current serialized contract format version.
    pub const VERSION: u32 = 4;

    /// Canonicalizes contract uses and wraps them in the current format.
    #[must_use]
    pub fn from_contract_uses(mut uses: Vec<ContractUse>) -> Self {
        canonicalize_contract_uses(&mut uses);
        Self::from_normalized_contract_uses(uses)
    }

    pub(in crate::contract) fn from_normalized_contract_uses(mut uses: Vec<ContractUse>) -> Self {
        // Unconditional reads add no activation context; show placed claims before those summaries.
        uses.sort_by(|left, right| {
            left.source_expr.cmp(&right.source_expr).then_with(|| {
                let left_summary = left.path.0.is_empty() && left.condition.is_unconditional();
                let right_summary = right.path.0.is_empty() && right.condition.is_unconditional();
                left_summary.cmp(&right_summary)
            })
        });
        Self {
            version: if shared::fits_flat(&uses) {
                FLAT_VERSION
            } else {
                Self::VERSION
            },
            uses,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct FlatDocument<Uses> {
    version: u32,
    uses: Uses,
}

impl Serialize for ContractDocument {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.version == FLAT_VERSION && shared::fits_flat(&self.uses) {
            return FlatDocument {
                version: FLAT_VERSION,
                uses: &self.uses,
            }
            .serialize(serializer);
        }
        SharedDocument::from_uses(&self.uses)
            .ok_or_else(|| serde::ser::Error::custom("incomplete predicate graph"))?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ContractDocument {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum WireDocument {
            Shared(SharedDocument),
            Flat(FlatDocument<Vec<ContractUse>>),
        }
        match WireDocument::deserialize(deserializer)? {
            WireDocument::Flat(FlatDocument {
                version: FLAT_VERSION,
                uses,
            }) => Ok(Self {
                version: FLAT_VERSION,
                uses,
            }),
            WireDocument::Shared(document) if document.version == Self::VERSION => Ok(Self {
                version: Self::VERSION,
                uses: document
                    .into_uses()
                    .ok_or_else(|| D::Error::custom("invalid predicate or condition reference"))?,
            }),
            WireDocument::Flat(_) | WireDocument::Shared(_) => {
                Err(D::Error::custom("unsupported contract version"))
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/contract/document.rs"]
mod tests;
