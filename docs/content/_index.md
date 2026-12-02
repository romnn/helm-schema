---
title: helm-schema
description: "Generate a JSON Schema for a Helm chart's values.yaml by analyzing the chart's templates."
toc: false
intro:
  lead: >-
    Generate a JSON Schema for a Helm chart's `values.yaml` by **analyzing the chart's templates**,
    so Helm rejects a mistyped value before it renders a broken manifest.
  install:
    - via: Homebrew
      command: brew install --cask romnn/tap/helm-schema
    - via: mise
      command: mise use github:romnn/helm-schema
    - via: Cargo
      command: cargo install --locked helm-schema-cli
---

{{% example "examples/hero/templates/deployment.yaml" %}}

From that template, `helm-schema` writes:

{{% example path="schemas/hero.json" title="values.schema.json" options="collapse=19 hl_lines=[9,10,11]" %}}

`replicaCount` reaches a Deployment's `spec.replicas`, so the schema gives it that field's `int32`
type and Kubernetes' own description, though `values.yaml` only sets `replicaCount: 1`.

With that schema, Helm rejects a misspelled key before it renders:

```console
$ helm template ./web --set replicaCont=3
Error: values don't meet the specifications of the schema(s) in the following chart(s):
web:
- at '': additional properties 'replicaCont' not allowed
```

## How it works

1. `helm-schema` reads the chart's templates, and those of its dependencies under `charts/`, and
   finds every `.Values` path they use.
2. It follows each value through `if`, `with`, `range` and `default` into the resource field it
   renders, and types it from the Kubernetes or CRD schema of that field.
3. It writes one Draft-07 schema. Saved as `values.schema.json` beside `values.yaml`, it is what
   Helm checks values against on `install`, `upgrade`, `lint` and `template`.

## Get started

In the chart's parent directory:

```sh
helm-schema ./web \
  -o web/values.schema.json
```

Then:

- **[Getting started]({{< ref "docs/getting-started.md" >}}):** a worked example, from installing
  to the error Helm prints.
- **[Continuous integration]({{< ref "docs/ci.md" >}}):** keep the committed schema in sync with
  the chart.
- **[Schema overrides]({{< ref "docs/guide/overrides.md" >}}):** fill in what the templates do not
  say.
