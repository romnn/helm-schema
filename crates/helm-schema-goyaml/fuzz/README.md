# Fuzzing `helm-schema-goyaml`

Coverage-guided fuzzing with [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer and
AddressSanitizer) for the port of Helm's YAML reader: go-yaml v2.4.3 behind sigs.k8s.io/yaml v1.6.0,
as Helm 4.2.3 links them.
This crate is its own Cargo workspace (the empty `[workspace]` table in `Cargo.toml`) with its own
`Cargo.lock`, so it stays out of the repository workspace and its stable toolchain.
Its `rust-toolchain.toml` pins nightly, which libFuzzer's `-Z sanitizer` needs.

The in-process targets check the port against itself and against small Go-derived definitions.
Go itself is too slow for libFuzzer's inner loop, so the corpus is replayed through the pinned
`goyamlsweep` oracle afterwards (see [Go replay](#go-replay)).

## Targets

| Target             | Input                                                        | What it checks                                                                                                                                                                                                                     |
| ------------------ | ------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `read`             | any bytes                                                    | No panic, hang or unbounded memory. `read_document`, the owned fast path behind `unmarshal`, `decode_events` and a syntax-only reader agree; every JSON target conversion returns.                                                  |
| `chunk_invariance` | 8-byte partition seed, then YAML                             | The whole input and random byte partitions agree exactly, and so do character steps and random string partitions. Bytes and characters agree except provisional syntax before a reader error (see below).                       |
| `merge_key`        | 8-byte header (lead lengths and fills, merge point, seed), then text | Two readers that differ only in a one-line comment lead read the same body. When `ReaderControl::phase_free` merges their keys and the continuation is permitted and BOM-free, both report identical results. |
| `stages`           | width byte, then text                                        | Helm's splitter against Helm v4.2.3's `SplitManifests` regex split; Sprig `indent`/`nindent`, `trim` and `<no value>` removal against their Go definitions; `quote` round-trips through Go's unquoting.                       |
| `structured`       | an `arbitrary` YAML stream                                   | Block and flow collections, every scalar style, anchors and aliases, tags, directives, multi-document streams and comments, printed and fed to the `read`, `chunk_invariance` and `stages` checks.                               |

The checks live in `src/checks.rs`, shared by the targets and the corpus export.

### The merge rule

`merge_key` tests the guarded rule from the phase judgment (`transfer/layout-astra-phase-judgment.md`):
forget the 512-byte validation phase only at a complete UTF-8 boundary, with no pending invalid
character and no U+FEFF at the decoded-buffer head or in unread lookahead, and only while the
continuation stays permitted and BOM-free through the chunk end.
`ReaderControl::phase_free` is the state half; the target checks the continuation half.
It prints running counts of rule-satisfying merges; any violation is a crash.
The judgment's two counterexamples, a U+FEFF queued before the merge point, are seeds here and
Go-recorded regression cases in `../tests/fixtures/goyaml-conformance.toml`, where
`merge_rule_forgets_only_unobservable_phases` shows that Go observes the phase and the rule
refuses to merge them.

### Provisional syntax before a reader error

Go validates a whole raw window before scanning it, so it reports no syntax for an input whose
first window holds a forbidden character. The port delivers syntax provisionally and retracts it
when the window commits the error. The byte path cannot scan until three bytes select the encoding,
while a character step scans at once, so before a reader error the byte path's provisional syntax is
a prefix of the character path's. `chunk_invariance` checks that prefix relation and exact equality
everywhere else.

## Run

From this directory, with the host triple passed explicitly (cargo-fuzz otherwise defaults to the
triple its own binary was built for):

```bash
TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
mise x cargo:cargo-fuzz@0.13.2 -- cargo-fuzz run --target "$TRIPLE" read corpus/read seeds/read -- \
  -max_len=8192 -timeout=10 -rss_limit_mb=2048 -max_total_time=600
```

The same works for every target name. A crashing input is written to `artifacts/<target>/`;
reproduce it by passing the file instead of the corpus directories.
Long campaigns use `-fork=1 -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1`, so one finding
does not stop a target.

## Corpus

`seeds/<target>/` holds the committed seeds: chart `values.yaml` files and the first manifests of
the charts' default renders from `../../../testdata/charts` (rendered by `goyamlsweep render` and
split by Helm's splitter), truncated to about 2 KiB at a line boundary, with each target's header.
`merge_key` also holds the phase judgment's counterexamples and their BOM-free twins.
libFuzzer grows the live corpus in `corpus/<target>/`, which is git-ignored.
Minimize it with `cargo-fuzz cmin --target "$TRIPLE" <target> corpus/<target>`.

## Go replay

1. Export the corpora as reader and stage inputs. The export also replays the `merge_key` corpus
   through the merge rule and prints the verdict counts:

   ```bash
   cargo run --release --example export -- /path/to/export.json \
     read=corpus/read chunk_invariance=corpus/chunk_invariance merge_key=corpus/merge_key \
     stages=corpus/stages structured=corpus/structured
   ```

2. Build the oracle (`task build:goyamlsweep` at the repository root) and replay:

   ```bash
   GOYAML_CONFORMANCE_INPUTS=/path/to/export.json GOYAML_CONFORMANCE_OUT=/path/to/found.toml \
     cargo nextest run -P integration -p helm-schema-goyaml --test conformance -E 'test(=fuzz_corpus_matches_go)'
   ```

   It compares accept/reject, error kind, line and message, the event sequence, the first-document
   end, the decoded tree, every sigs JSON target (with Go's unordered handling of colliding
   coerced keys) and all stage outputs. Every disagreement is shrunk against the oracle and
   written to `GOYAML_CONFORMANCE_OUT` with the oracle's reply.

3. Fix the port, then add the entries to `../tests/fixtures/goyaml-conformance.toml`; the
   `conformance` tests replay them without Go.

## Known issues

`known-issues/` documents findings that are not port bugs; see its README.
Do not copy its inputs into `seeds/` or `corpus/`.
