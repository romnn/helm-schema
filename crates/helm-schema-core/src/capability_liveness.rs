use crate::{ApiPresenceQuery, CapabilityGuard, HelperBranch, HelperBranchBody};

/// Authoritative answer to a parsed `.Capabilities.APIVersions.Has` query for
/// a specific Kubernetes version.
pub trait CapabilityOracle: Send + Sync {
    /// Returns an authoritative presence answer, or `None` when uncertain.
    fn capability_has_query(&self, query: &ApiPresenceQuery) -> Option<bool>;
}

/// The stable API versions that Helm finds without a cluster: those of its own client, and never a
/// kind (`DefaultVersionSet`, `pkg/chart/common/capabilities.go`).
pub const HELM_STABLE_API_VERSIONS: &[&str] = &[
    "admissionregistration.k8s.io/v1",
    "apiextensions.k8s.io/v1",
    "apps/v1",
    "authentication.k8s.io/v1",
    "authorization.k8s.io/v1",
    "autoscaling/v1",
    "autoscaling/v2",
    "batch/v1",
    "certificates.k8s.io/v1",
    "coordination.k8s.io/v1",
    "discovery.k8s.io/v1",
    "events.k8s.io/v1",
    "flowcontrol.apiserver.k8s.io/v1",
    "networking.k8s.io/v1",
    "node.k8s.io/v1",
    "policy/v1",
    "rbac.authorization.k8s.io/v1",
    "resource.k8s.io/v1",
    "scheduling.k8s.io/v1",
    "storage.k8s.io/v1",
    "storagemigration.k8s.io/v1",
    "v1",
];

/// Whether `.Capabilities.APIVersions.Has api` is true wherever the chart is rendered for the
/// oracle's release: in a cluster of it and without one. It is never certain that a version is
/// missing, because `--api-versions`, another release or a CRD adds it.
#[must_use]
pub fn is_certainly_served(api: &str, oracle: &dyn CapabilityOracle) -> bool {
    HELM_STABLE_API_VERSIONS.contains(&api)
        && ApiPresenceQuery::parse_helm_literal(api)
            .and_then(|query| oracle.capability_has_query(&query))
            == Some(true)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GuardLiveness {
    Live,
    Dead,
    Unknown,
}

/// Resolve a typed-branch chain to the literal alternatives the chart would
/// emit at runtime for the target K8s version. If a non-empty branch is not
/// statically decidable, return no chosen branch so callers preserve all
/// candidates instead of collapsing ambiguity to source order.
#[must_use]
pub fn live_literals<O: CapabilityOracle + ?Sized>(
    branches: &[HelperBranch],
    oracle: &O,
) -> Vec<String> {
    for branch in branches {
        if branch.body.is_empty() {
            continue;
        }
        match guard_liveness(branch.guard.as_ref(), oracle) {
            GuardLiveness::Dead => continue,
            GuardLiveness::Unknown => return Vec::new(),
            GuardLiveness::Live => {}
        }
        match &branch.body {
            HelperBranchBody::Literals { values } => return values.clone(),
            HelperBranchBody::Nested { branches: nested } => {
                let inner = live_literals(nested, oracle);
                if !inner.is_empty() {
                    return inner;
                }
            }
        }
    }
    Vec::new()
}

fn guard_liveness<O: CapabilityOracle + ?Sized>(
    guard: Option<&CapabilityGuard>,
    oracle: &O,
) -> GuardLiveness {
    match guard {
        None => GuardLiveness::Live,
        Some(CapabilityGuard::Opaque { .. }) => GuardLiveness::Unknown,
        Some(CapabilityGuard::Has { api }) => ApiPresenceQuery::parse_helm_literal(api)
            .and_then(|query| oracle.capability_has_query(&query))
            .map_or(GuardLiveness::Unknown, bool_liveness),
        Some(CapabilityGuard::NotHas { api }) => ApiPresenceQuery::parse_helm_literal(api)
            .and_then(|query| oracle.capability_has_query(&query))
            .map_or(GuardLiveness::Unknown, |has| bool_liveness(!has)),
    }
}

fn bool_liveness(live: bool) -> GuardLiveness {
    if live {
        GuardLiveness::Live
    } else {
        GuardLiveness::Dead
    }
}
