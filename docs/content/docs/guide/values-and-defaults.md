---
title: Values and defaults
description: The composed values document, types from default literals, declared defaults, the closed values root, and required fields.
weight: 2
---

# Values and defaults

Beyond where a value is used, `helm-schema` reads how the chart sets its defaults: in the composed
`values.yaml` and in `default` calls in the templates.

## The composed values

Before analysis, `helm-schema` builds one values document, as Helm does, from:

- the chart's own `values.yaml`;
- each subchart's defaults, under its dependency key;
- each subchart's `global` values, merged into the top-level `global`.

It shapes the schema and gives each path its default. `--no-subchart-values` leaves out the defaults
of the subcharts under `charts/`; see [Subcharts]({{< ref "subcharts.md" >}}).

Values files passed with `-f` or `--values` only add documentation: their comments can become
`description`s, but they never add a type or a key.

## Types from `default` literals

A common Helm pattern ships `null` in `values.yaml` and falls back to a literal in the template:

{{% example "examples/defaults/values.yaml" %}}

{{% example "examples/defaults/templates/deployment.yaml" %}}

In `default <literal> .Values.X`, or `.Values.X | default <literal>`, the literal gives `X` its
type: a string, an integer, a number or a boolean. With the `null` default, the schema is a union:

{{% example path="schemas/defaults.json" title="values.schema.json" options="collapse=40" %}}

`replicaCount` and `nameOverride` each accept:

- **a value Helm treats as empty:** `null`, `""`, `0`, `false` or an empty list or map, which the
  `default` replaces. This is the first member, `not` of the non-empty forms.
- **`null`**, the shipped placeholder.
- **the literal's type:** an integer for `replicaCount`, a string for `nameOverride`.

A fallback that is not a literal, such as `default .Chart.Name .Values.X` or
`default (printf "%s" .Y) .Values.X`, gives no type, since its type is only known when Helm runs.
It still counts as a fallback for [required fields](#required-fields).

## Declared defaults and the closed root

Two checks in the default schema come from how the chart is written rather than from what Helm needs
([How it works]({{< ref "/docs/how-it-works.md#recovered-constraints-and-authoring-assertions" >}})
explains the difference). Each has a flag that turns it off without changing any other constraint:

- **`--open-root`:** leaves out `additionalProperties: false` at the values root, so a top-level key
  that no template reads passes, misspelled or not. Nested objects, Kubernetes types and requirements
  stay as they are, and a dependency's values stay open either way.
- **`--declared-types annotate`:** keeps each default in `values.yaml` as documentation, with its
  name and description, but no longer asserts its type. With the default, `assert`, a chart that
  ships `replicas: 1` rejects `replicas: "3"` where nothing else types the value.

The schema records both settings in its `x-helm-schema-policy` annotation, under `authoring`.

Helm's `global` is always allowed at the values root and at every dependency's root, in any shape.
Where templates read members of it, those members are checked, and the rest stays open to the values
other charts share.

## Required fields

The schema requires a value that the templates always render, where a missing value would fail the
render or give an invalid resource. Helm checks the values merged with the chart's defaults, so a
key the chart's `values.yaml` sets is only missing when a user sets it to `null`.

`--infer-required` also requires the values a template tests unconditionally, at its top and inside
no other condition:

```helm
{{- if .Values.provider }}
...
{{- end }}
```

```sh
helm-schema ./mychart --infer-required
```

A value with any `default` fallback is never required this way, since the chart handles it being
unset:

```helm
{{ default "myapp" .Values.nameOverride }}
```

`--infer-required` goes beyond what Helm needs, so it is off by default and only the command line
turns it on; `helm-schema.yaml` cannot.

> [!NOTE]
> Requiredness comes from unconditional tests, not from a missing default. A value without a default
> that is only used inside another condition is not required, since the template does not need it in
> every render.
