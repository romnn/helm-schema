# 0032. Kubernetes version chain: explicit versions plus a bounded lookup-only fallback

Status: Accepted
Date: 2026-05-18 (README `--k8s-version-fallback`, cc2662e6); amended 2026-12-24 (a version names a release, not a flavour)

## Context

Charts in the wild still ship APIs removed from current Kubernetes releases
(for example `policy/v1beta1` and `networking.k8s.io/v1beta1`, both removed
in v1.25). Looking them up only at the configured version finds no schema.
CLAUDE.md lists "version fallback to reach older Kubernetes schema bundles for
removed APIs" as an acceptable bounded heuristic.

## Decision

`--k8s-version` is repeatable: the first value is the primary (default
`v1.35.0`), further values are explicit fallbacks in user order. With a
single explicit version, `--k8s-version-fallback=auto|<N>` appends a
descending window of `N` older minors (`auto` = 15, sized to the realistic
deprecation horizon). Auto-fallback versions are escape valves for schema
lookup only: they do not take part in API-version inference. A
non-primary answer emits `ResolvedFromFallbackVersion`.
`--strict-k8s-version` disables the auto-fallback.

A version names a Kubernetes release. Which upstream flavour holds the
documents never changes a verdict: `v1.35.0`, `v1.35.0-standalone` and
`v1.35.0-standalone-strict` declare the same fields, and differ in how far they
spell out two rules of the API server. The provider therefore reads every
Kubernetes document by both rules before anything else sees it:

- null is the empty value of a place's type and leaves a field unset, so a place
  admits null unless it is a property its object requires;
- strict field validation, which `helm install` and `helm upgrade` ask for,
  refuses a field the type does not declare, so an object that declares
  properties has no others. Types without declared properties (`RawExtension`,
  `FieldsV1`, `JSON`) and maps stay open.

The rules leave a `-standalone-strict` document as it is except at an
int-or-string or a quantity, so the CLI's default and the corpus's release mean
the same thing.

## Consequences

- The fallback is bounded, explicit and diagnosable, as CLAUDE.md requires
  of heuristics.
- Excluding fallback directories from inference prevents a historical
  apiVersion (such as `policy/v1beta1` for a PodDisruptionBudget) from
  making inference spuriously ambiguous against the primary.
- The auto window is rejected together with several explicit versions and is
  mutually exclusive with `--strict-k8s-version`.
- Cache files keep upstream's bytes under the version directory the user named,
  so offline runs, plain-only mirrors and `--strict-k8s-version` behave as
  before. The rules have no switch, so no cache key names them.
- Reading `-standalone-strict` first instead was rejected: it drops the
  self-referencing `CustomResourceDefinition`, answers differently on a warm
  plain cache, and inlines the definitions whose names the output shows.
- No flavour states the first rule for an int-or-string or a quantity: null
  matches both alternatives of the `oneOf` that upstream writes there, or
  neither. The provider puts null beside the `oneOf` of an optional place, as the
  server reads it: a quantity becomes zero, a pointer stays unset.
- A misspelled field below a Kubernetes object is refused at every version. Before
  2026-12-24 the default version accepted it.
- Two differences between the flavours remain: only the standalone ones fix the
  `apiVersion` of a StatefulSet's `volumeClaimTemplates` and of list items, and
  only the others publish the CustomResourceDefinition kinds.
- Capability queries are answered at the primary version only (ADR [0029](0029-tri-state-upstream-first-capability-oracle.md)).
- The primary version is a fixed default, not derived from the chart's
  `kubeVersion`; the range-based replacement remains queued in
  `plan/schema-bug-hunt-v1-round8-handoff.md` §4.

## References

- CLAUDE.md "When heuristics are appropriate" (version fallback)
- `README.md` "Kubernetes schema configuration"
- `crates/helm-schema-k8s/src/kubernetes_openapi/version_chain.rs`,
  `crates/helm-schema-k8s/src/kubernetes_openapi/server_reading.rs`,
  ADR [0034](0034-opt-in-tiered-apiversion-inference-that-abstains.md)
- Commit cc2662e6 (2026-05-18)

Historical guide: `3a50e8d39e5549dbc85fadc8069d6175187ba79b:AGENTS.md`.
