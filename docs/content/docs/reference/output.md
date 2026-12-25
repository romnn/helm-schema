---
title: Output
weight: 2
---

# Output

`helm-schema` emits a single **JSON Schema, Draft-07**, rooted at the Helm values object and written to standard output (or `--output <FILE>`). This page describes the shape of that output and the flags that control it.

## Anatomy

```json
{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "definitions": { "…": "…" },
  "additionalProperties": false,
  "properties": { "…": "…" },
  "allOf": [ "…" ],
  "type": "object",
  "x-helm-schema-generated": true
}
```

- **`$schema`** — always Draft-07. This is the dialect Helm validates against.
- **`type: object`** and **`additionalProperties: false`** — the root is the values object, and only keys the chart actually consumes are allowed. Unrecognized keys are rejected, which is what catches typos.
- **`properties`** — one entry per value path the chart reads, typed from template use and resolved resource fields.
- **`allOf`** — conditional structure produced from template control flow (`if`/`then`, guard-scoped constraints). See [Template analysis]({{< relref "/docs/guide/template-analysis.md" >}}).
- **`definitions`** — interned subtrees shared by `$ref` (see [Minimization](#minimization)), plus a few reusable building blocks such as `helm-truthy`.
- **`x-helm-schema-generated: true`** — a marker identifying the file as machine-generated.

## Recurring building blocks

Some `definitions` entries appear across many charts:

| Definition | Meaning |
|---|---|
| `helm-truthy` | Helm's notion of "truthy" — anything other than `false`, `0`, `""`, an empty list, or an empty map. Used to model `if`/`with` guards precisely rather than assuming a boolean. |
| An int-or-string pattern (e.g. `values/replicas@anyOf(1)`) | Accepts Helm's quoted-integer form (`"3"`) alongside a numeric field, because a quoted number renders and validates the same as the bare number. |

Every `definitions` entry `helm-schema` creates is named by a schema path. By
default (`--defs-names source`) the path says where the definition's content
comes from:

- `k8s/io.k8s.api.core.v1.SecurityContext`,
  `k8s/deployment-apps-v1/spec.template.spec.containers@items`,
  `crd/monitoring.coreos.com/prometheus_v1/spec.containers@items`: a Kubernetes
  or CRD schema, named by its type or document and the pointer inside it;
- `values/agents.containers.agent.securityContext`: a position in the values
  schema. When the same content occurs in several places, the smallest path
  wins, so a name changes only when a smaller occurrence is added or removed;
- `when/agents.enabled:t+agents.mode=fast/then/agents.image`: a conditional
  fragment without a stable position (it sits below an `allOf`/`anyOf` arm,
  whose index shifts when an unrelated arm is added), named by the values
  paths its `if` tests and its `then`/`else` constrain;
- `constrains/image.pullPolicy+image.tag`: any other such fragment, named by
  the values paths it constrains;
- `values/agents/string:uri;image-repository-to-pull`: such a fragment that
  constrains no values path (a leaf), named by what it is below the nearest
  stable path above it: its `type` with `:format`, `=value` and the first
  words of its description (or `;pattern-…`), `not/<inner>`,
  `anyOf/<member>+<member>`, `:name` for a named definition, or
  `keywords/<its keywords>`.

A path in a `when/` or `constrains/` name carries the operator its schema
states: `=v` for `const`/`enum`, `!=v` for a negated one, `:name` for a
reference to a named definition (`:t` is Helm truthiness), `?` for a key that
is only required; `@items` and `@*` step into array items and map values.
Paths are sorted and joined by `+`; a long list ends in `+Nmore`, long values
and names are cut and marked `...`. Fragments with equal names are numbered
`@2`, `@3`, … in the order of their content, so an unrelated fragment never
renames them.

Property steps are written `.name`; every other step carries an `@` marker,
such as `@items`, `@additionalProperties`, `@anyOf(1)`, `@then`, or
`@patternProperties('(5e)a')`. A property name other than letters, digits,
`_` and `-` is quoted, and characters a URI fragment cannot carry are written
as `(hex)`. A reference at the root of a definition adds `@ref`, and a name
that is already taken receives an `@2`, `@3`, … suffix.

`--defs-names destination` names each definition after its first reference
instead, visiting object keys in sorted order and the definitions in the
order they are first reached. Named building blocks such as `helm-truthy`
keep their names.

`--defs-names destination` names are positions and do cross `allOf`/`anyOf`
indexes, so adding or removing a conditional can rename the definitions below
later arms.

## `$ref` handling

By default the output is **self-contained**: external file/URL `$ref`s discovered during analysis are resolved and re-homed into root-level `definitions`, so the schema stands alone while still sharing referenced subschemas.

| Flag | Effect |
|---|---|
| *(default)* | Resolve external refs into root-level `definitions`. |
| `--keep-refs` | Leave external `$ref` strings exactly as-is. |
| `--inline-refs` | Fully inline resolved refs instead of writing `definitions`. |

`--keep-refs` and `--inline-refs` are mutually exclusive.

## Minimization

Branch-scoped guard arms tend to repeat large fragments. By default, `helm-schema` interns repeated subtrees into root-level `definitions` and references them with `$ref`. Definitions used at one sibling-free reference are inlined when they can be moved safely and are non-recursive. This is an **output-only** transform — it never affects inference — and it matters in practice: it substantially reduces large schemas and speeds up downstream validators.

```bash
# Keep everything inline (larger, but no $ref indirection)
helm-schema ./mychart --no-minimize
```

Minimization is lossless, so it cannot guarantee that every schema fits
Helm's 5 MiB chart-file limit. Disabling it generally makes both the file and
downstream validator compilation larger.

## Size limit

Helm refuses chart files larger than 5 MiB (5,242,880 bytes). Default output
stays pretty JSON with readable `definitions` names through that limit, including
the final newline. Above it, `helm-schema` automatically writes compact JSON
with short base-62 definition keys (the most referenced definition getting
the shortest one) and prints a one-line note on stderr with the reason and
resulting size. A schema that is still too large refers to its definitions by
name instead of by path: `"$ref": "#a"` for the entry with `"$id": "#a"`, which
is standard Draft-07. If even that exceeds the limit, it writes the compact schema
with a warning that Helm will refuse the chart. Size never causes an error:
other validators may accept larger files.

`--output-layout pretty` always keeps pretty JSON and readable names;
`--output-layout compact` always uses compact JSON and short names.
Both write the requested layout and warn when it exceeds the limit.
The deprecated `--compact` (JSON whitespace only) and `--shorten-defs`
(definition names only) flags preserve their independent behavior and cannot
be combined with an explicit `--output-layout`.
To request a map of short keys (an empty object when names are unchanged):

```bash
# generate and shorten in one step
helm-schema ./mychart --output-layout compact --defs-map defs-map.json -o values.schema.json
# or shorten a reviewed readable schema
helm-schema shorten values.readable.json values.schema.json --map defs-map.json --compact
```

Shortening is a one-to-one rename of the same schema. The map file lists the
readable name of every short key, so a Helm or validator error that mentions
`#/definitions/2b` can be translated back
(`helm_schema::output::expand_short_definition_names`).

`helm-schema lint` and `helm-schema template` do all of this for one Helm run:
they shorten the chart's root schema in a temporary copy, run Helm on it, and
translate Helm's output back to readable names (see
[CLI reference]({{< relref "cli.md" >}})).

## Emission profiles

The default `full` profile emits every supported constraint. For exceptionally
conditional charts, the `lean` profile omits document-level conditional
validation while preserving base path, type, values-default, and provider
constraints:

```bash
helm-schema ./mychart --profile lean --compact
```

Lean is an output policy over the same analysis result, not a separate
inference mode. Removing conditional refinements can only widen acceptance:
the lean schema may admit a value that the full schema rejects, but it must
not reject one that full accepts. This trade-off reduces schema size and
Helm validator compilation cost on arm-heavy charts.

## Formatting

| Flag | Effect |
|---|---|
| `--output-layout auto` *(default)* | Pretty JSON with readable names; compact JSON with short names when pretty exceeds Helm's limit. |
| `--output-layout pretty` | Always pretty JSON with readable names. |
| `--output-layout compact` | Always single-line JSON with short definition names. |
| `--compact`, `--shorten-defs` | Deprecated independent whitespace and definition-name controls; conflict with explicit `--output-layout`. |
| `--strip-descriptions` | Drop `description` annotations (schema-aware: a property named `description` is preserved). Useful when the upstream Kubernetes descriptions make the file larger than you want. |

## Determinism

Given the same chart, options, and upstream schemas, repeated runs produce **byte-identical** output. Object keys are ordered and any iteration that could affect the emitted JSON is sorted, so the file is safe to commit and diff in CI. See [Continuous integration]({{< relref "ci.md" >}}).
