# Helm v4.3.3, its memo patch and the validator performance patch

The source tree holds no Helm sources. `go.mod` requires the tagged module
`helm.sh/helm/v4 v4.3.3`, pinned by `go.sum`
(`h1:vg9PIJylWMmDbodbGctjtV+BOwRk+wzXLcJvRvCecGA=`). `stage/main.go` (run by
`task build:helmsweep` and `task test:helmsweep`) builds from a build-local
copy under the target directory, never the source tree:

1. `go mod download helm.sh/helm/v4@v4.3.3` and
   `github.com/santhosh-tekuri/jsonschema/v6@v6.0.3` (`GOFLAGS=-mod=mod`; Go
   verifies both zips against `go.sum`);
2. copies the modules from `GOMODCACHE` to `<build>/third_party/helm-v4.3.3`
   and `<build>/third_party/jsonschema-v6`, writable, next to a copy of this
   module's sources;
3. refuses unless each copy's content digest (sha256 of `shasum -a 256` over
   every file, paths in C sort order) is the pinned one
   (`c414a5cc…2ca0a0f3` for Helm v4.3.3; `a100922e…53c11e77` for
   jsonschema/v6 v6.0.3);
4. applies `helm-memo.patch` and `jsonschema-perf.patch` with
   `git apply --check`, then `git apply` (no fuzz; any reject refuses);
5. appends `replace helm.sh/helm/v4 => ./third_party/helm-v4.3.3` and
   `replace github.com/santhosh-tekuri/jsonschema/v6 => ./third_party/jsonschema-v6`
   to the build copy's `go.mod`.
   The staged Helm module also replaces `github.com/santhosh-tekuri/jsonschema/v6`
   with `../jsonschema-v6`, so both programs build against the same validator.

The Helm patch changes `pkg/chart/common/util/jsonschema.go` (patched SHA-256
`4e1abb4bd3cd5df23722ecdb6df4ebbd6996cdf4de3a4c035b01acaa08c0c277`)
and exposes the existing private install metadata visitor from
`pkg/action/validate.go` (patched SHA-256
`b4d486d206cabc33b7b2c4326b736b608aa541008c05831f697bb4af179235c0`)
for sidecar evidence.
The bridge delegates directly and changes no install behavior.
Patch SHA-256: `a498df42782874c7ec75b62d02a123355adbb1cb97fa00acb5383a0ff76b6c3b`.
`TestVendoredHelmIsUpstreamPlusOnePatch` pins the patched sources, the staged `go.mod`,
and all unchanged files.

## The Helm change (`helm-memo.patch`)

`ValidateAgainstSingleSchema` keeps upstream's panic recovery, its logging,
`Validate` and the `JSONSchemaValidationError` wrapping on every call. Both
`jsonschema.UnmarshalJSON` and compilation move into `compileMemoized`, so a
memo hit skips re-unmarshaling the schema JSON bytes while invalid JSON or
failed compiles always run upstream's unmarshal and compile path:

- The memo is keyed by SHA-256 of exact schema bytes. Sweep retains warmed
  schemas until their chart completes, so overlapping charts do not evict each
  other before validation. Resident `serve` sets a two-entry limit before
  accepting commands. A hit promotes its entry. Concurrent callers
  share a pending compile while its entry remains retained; eviction drops only
  the cache reference, so active validators and waiters remain valid. An evicted
  compile is not reinserted. Capacity bounds entries, not schema size or total
  process memory.
- On a miss, `compileSchema` runs upstream's loader (`deniedURLLoader` for
  `file`/`http`/`https` and `urnLoader` for `urn`),
  `AddResource("file:///values.schema.json", …)` and `Compile`
  sequence unchanged. The loader is wrapped only to record whether it ran.
- Only a successful compile that loaded no external resource is kept: a
  failed compile, or one whose result depends on a URN or denied external
  loader, compiles again on every call exactly as upstream does.
- The compiled `*jsonschema.Schema` is shared read-only. jsonschema/v6's
  `Schema.Validate` allocates a fresh validator and error tree per call and
  only reads the compiled schema; `TestConcurrentValidationMatchesFreshCompiles`
  checks this under `go test -race`.
- `DropCompiledSchema` forgets one schema (the sweep drops a chart's schemas
  once its rows are done); `CompiledSchemaMemoStats` reports compiles and hits.

`ResetUnresolvedURNWarnings` clears upstream's process-wide warning history
between resident commands, under the driver's exclusive lock. Each command
therefore emits the warnings a fresh CLI process would emit. Validations
within one command still share upstream's once-per-URN warning behavior.

No `slog` default, `log` output, `URNResolver`, archive limit or environment
setting is touched by the patch.

## Staged validator performance patch (`jsonschema-perf.patch`)

`go.mod` and `go.sum` remain pinned to Helm v4.3.3's exact requirement set,
including upstream `github.com/santhosh-tekuri/jsonschema/v6 v6.0.3`
(`h1:1EYB5IzjZawrrnELUi78f9fPu57HuXjmddZPjrls/28=`) with no module fork or
checked-in replacement. At build time, `stage/main.go` copies that verified
upstream module into `<build>/third_party/jsonschema-v6`, checks its pinned
content digest (`a100922e…53c11e77`), applies `jsonschema-perf.patch` strictly
(SHA-256 `1996e79bd79b0feacf4c12b9f47d990e957a6c362a94c7d6608c15eccf064cee`),
and appends `replace github.com/santhosh-tekuri/jsonschema/v6 => ./third_party/jsonschema-v6`
to the staged `go.mod`. `TestVendoredJSONSchemaIsUpstreamPlusOnePatch` pins
the four patched files (`compiler.go`, `root.go`, `roots.go`, `validator.go`)
and all 85 unpatched files; `helmsweep version` and verdict-cache keys bind
both patches.

`jsonschema-perf.patch` makes three semantics-preserving algorithmic fixes:

- **Indexed compile queue (`compiler.go`):** adds a `map[urlPtr]*Schema` index
  beside the ordered compile queue, replacing its linear `slices.IndexFunc` scan
  while preserving discovery order and schema reuse identity.
- **In-place subschema rollback (`root.go`, `roots.go`):** replaces
  `r.clone()` in `ensureSubschema` (which copied the entire `subschemasProcessed`
  and `resources` maps for every `#/d/<k>` definition) with a `rootUndo` journal
  recording newly inserted keys and reversing them on error.
- **Per-`Validate` Draft < 2019 DAG memo (`validator.go`):** memoizes pure
  `(schema, instance-location)` results within a single `Validate` call when
  `DraftVersion < 2019`, `meta == nil`, `uneval.isEmpty()`, no extensions, no
  active cycle, and no descendant cycle or Draft >= 2019 dynamic scope was
  observed (`sawCycle` / `sawDynamic`), using non-mutating `errBoolFailed` /
  `errCycleFailed` sentinels for boolean-only checks while still constructing
  full `ValidationError` trees on top-level rejections, plus an `objValidate`
  property-iteration fast path when `PatternProperties`, `AdditionalProperties`,
  and `uneval` are empty. (Upstream v6.0.3 already passes `strconv.Itoa(evaluated+i)`
  for `additionalItems` and `items2020`, so no separate `validateValAt` wrapper
  is needed.)

To drop the staged validator patch, remove the `jsonschema-v6` staging block
from `stage/main.go` and `jsonschema-perf.patch`, and update `main.go`,
`memo_test.go`, `taskfile.yaml`, and `README.md`.
Re-run the stock-versus-replacement corpus compile/verdict comparison and
`task build:helmsweep` / `task test:helmsweep` before landing.

The parity comparison must include the documents Helm actually validates:
the values lint rule's defaults plus overrides, the template lint rule's
coalesced values, and the template/install action's coalesced values.
Capture `values.AsMap()` at `ValidateAgainstSingleSchema`, before compilation
so failed schemas remain visible, and replay the captured JSON under both
validators with the same schema bytes.
Synthetic merges cannot replace this coverage: Helm deletes null overrides
and coalesces dependency defaults and globals differently at these boundaries.
Report accepted and rejected counts per chart and boundary, identical compile
errors separately, and commands that exit before reaching a boundary.
