# 0030. Managed cache layout: per-source namespaces and a version marker

Status: Accepted
Date: 2026-05-18 (README and provider code introduced in cc2662e6); amended 2026-12-25 (a cache root is never wiped)

## Context

Users can add upstream mirrors with `--k8s-schema-mirror` and
`--crd-catalog-mirror`. If mirror content shared the default catalog's cache
slots, a mirror could silently mask the default catalog, and directories left
by a previously configured mirror could keep influencing later runs. The
managed caches (`--k8s-schema-cache-dir`, `--crd-catalog-cache-dir`) also
change layout as the tool evolves; reading a layout written by a different
binary could return wrong or unreadable entries.

## Decision

- **Namespaces.** Both managed cache roots are namespaced per source:
  `default/` for the built-in upstream (yannh/kubernetes-json-schema for
  Kubernetes, datreeio/CRDs-catalog for CRDs) and, for each mirror, the first
  12 hex characters of `SHA-256(url)`. Sources are probed as an ordered chain,
  the default catalog first and mirrors in user order; the default catalog
  wins and a mirror's entry stays in its own namespace. Cache scans consult
  only the currently configured source ids.
- **Layout version.** The layout is not a stable compatibility surface during
  alpha. Each managed root carries a `CACHE_LAYOUT_VERSION` marker, checked
  once per root per process: a root without a marker gets one; a newer marker
  leaves the root unused and untouched (`CacheLayoutForwardIncompatible`).
  Kubernetes and CRD roots are versioned independently.
- **Nothing is wiped.** A root is a folder the user names, so it may hold
  anything. Only the per-source folders and the marker are used. Files of an
  older layout lie beside those folders, are never read, and stay. A new layout
  must therefore keep its entries at paths no earlier layout used, and raise
  the marker of the roots it writes to.

## Consequences

- Mirrors are alternate exact-version sources, not heuristics, so they are
  available in both strict and loose modes; directories of removed mirrors
  must not feed live apiVersion inference or cross-version hints.
- Negative-cache entries are keyed by `(source_id, bucket, filename)`, so a
  404 from one source never answers for another.
- A stale cache is recomputed rather than trusted (ADR [0028](0028-schema-cache-is-fetch-on-miss-never-an-oracle.md)); a
  forward-incompatible Kubernetes cache does not block CRD resolution.
- `--crd-override-dir` is hand-maintained content, only ever read and without a
  marker; mixing the two roles in one directory is rejected at CLI parse time
  (ADR [0031](0031-provider-chain-precedence-and-authoritative-overrides.md)). The committed test provider bundle carries the markers.

## References

- `README.md` "Cache layout (per-source namespacing)", "Cache compatibility
  policy (alpha)", `--k8s-schema-mirror`, `--crd-catalog-mirror`
- `crates/helm-schema-k8s/src/cache/source_id.rs`, `mirror_chain.rs`,
  `cache/negative_cache.rs`, `cache/layout_check.rs`,
  `crds_catalog/cross_scan.rs`
- `testdata/provider-bundle/*/CACHE_LAYOUT_VERSION`
- Commit cc2662e6 (2026-05-18)
- Until 2026-12-25 a populated root without a marker was wiped. The check for a
  populated root asked only for a folder name with a dot (CRDs) or like `v1.2`
  (Kubernetes), so a project folder with a `.git` lost every file.
