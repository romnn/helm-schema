---
title: Getting started
description: Install helm-schema, generate a schema for a chart, see Helm reject a wrong value with it, and read the schema.
# The pages this one replaced, so their old addresses still lead here.
aliases: ["/docs/introduction/", "/docs/installation/", "/docs/quick-start/"]
weight: 1
---

# Getting started

This page takes a small chart from no schema to Helm rejecting a wrong value. `helm-schema` reads
the templates itself and needs no cluster; Helm is only needed to see the result in step 3.

## 1. Install helm-schema

Pick one:

{{< tabs group="install" >}}
{{< tab name="brew" label="Homebrew" >}}

```sh
brew install --cask romnn/tap/helm-schema
```

{{< /tab >}}
{{< tab name="mise" label="mise" >}}

```sh
mise use github:romnn/helm-schema
```

{{< /tab >}}
{{< tab name="cargo" label="Cargo" >}}

Builds from source, which takes a few minutes. The crate is `helm-schema-cli`, and the binary it
installs is `helm-schema`.

```sh
cargo install --locked helm-schema-cli
```

{{< /tab >}}
{{< tab name="binary" label="Binary" >}}

Every [release](https://github.com/romnn/helm-schema/releases) has archives for:

- **Linux:** `x86_64` and `aarch64`.
- **macOS:** Intel and Apple Silicon.
- **Windows:** `x86_64` and `aarch64`.

Extract `helm-schema` from the archive for your platform and put it on your `PATH`.

{{< /tab >}}
{{< /tabs >}}

## 2. Generate a schema

Take this small chart, `quickstart`, with a Deployment and a Service:

{{< tabs group="chart-file" >}}
{{< tab name="values" label="values.yaml" >}}

{{% example "examples/quickstart/values.yaml" %}}

{{< /tab >}}
{{< tab name="deployment" label="deployment.yaml" >}}

{{% example "examples/quickstart/templates/deployment.yaml" %}}

{{< /tab >}}
{{< tab name="service" label="service.yaml" >}}

{{% example "examples/quickstart/templates/service.yaml" %}}

{{< /tab >}}
{{< /tabs >}}

Point `helm-schema` at the chart directory, or at a packaged `.tgz`, and write the schema where Helm
looks for it, beside `values.yaml`:

```sh
helm-schema ./quickstart --output quickstart/values.schema.json
```

Without `--output`, the schema goes to standard output, and warnings always go to standard error.
The first run downloads the Kubernetes schema of each resource the chart renders and caches it;
[Caching]({{< ref "reference/caching.md" >}}) says where, and how to run without network.

## 3. Let Helm check values

With the schema beside `values.yaml`, Helm checks the values on every `install`, `upgrade`, `lint`
and `template`. A values file with a misspelled key and an image written as one string:

```yaml {title="my-values.yaml"}
replicaCont: 3
image: nginx:1.27
```

Helm rejects it and names both mistakes:

```console
$ helm template ./quickstart -f my-values.yaml
Error: values don't meet the specifications of the schema(s) in the following chart(s):
quickstart:
- at '/image': got string, want object
- at '': additional properties 'replicaCont' not allowed
```

Without the schema, Helm renders until the template fails, and the misspelled key is never
reported:

```console
$ helm template ./quickstart -f my-values.yaml
Error: quickstart/templates/deployment.yaml:11:27
  executing "quickstart/templates/deployment.yaml" at <.Values.image.repository>:
    can't evaluate field repository in type interface {}
```

## 4. Read the schema

The schema's `properties` type each value, and its `allOf` holds the conditions. These are the
`properties`, as `jq .properties quickstart/values.schema.json` prints them, with every shared
definition written out in place (`--no-minimize`):

{{% example path="schemas/quickstart.json" key="properties" title="jq .properties" options="collapse=24" %}}

Nothing in the chart states a type, yet every value has one:

- **`replicaCount`** goes into `spec.replicas`, so it is an `int32`; the string member accepts a
  quoted number such as `"2"`.
- **`resources`** goes into a container's `resources`, so it gets the whole
  `ResourceRequirements` shape, though `values.yaml` only sets two limits.
- **The root** has `additionalProperties: false`, which reports a misspelled key, and `required`
  lists the values the templates always render.

[How it works]({{< ref "how-it-works.md" >}}) explains where each part comes from.

## 5. Keep it current

The schema changes whenever the templates do. The same chart and options always give the same
bytes, so commit `values.schema.json` and let CI regenerate it and fail on a difference:
[Continuous integration]({{< ref "ci.md" >}}) has the workflow.

Next:

- **[How it works]({{< ref "how-it-works.md" >}}):** what the schema is built from, and what it
  never guesses.
- **[Template analysis]({{< ref "guide/template-analysis.md" >}}):** how `if`, `with` and `range`
  shape the schema.
- **[Configuration]({{< ref "reference/configuration.md" >}}):** `helm-schema.yaml`, for a chart
  whose schema is too large or slow for Helm.
