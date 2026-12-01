---
title: Documentation
description: Guides and reference for helm-schema, from a first schema to every flag.
toc: false
---

# Documentation

The [README](https://github.com/romnn/helm-schema#readme) covers installing, the commands used most
and `helm-schema.yaml`. These pages go further:

- **[Getting started]({{< ref "getting-started.md" >}}):** a worked example, from installing to the
  error Helm prints for a wrong value.
- **[How it works]({{< ref "how-it-works.md" >}}):** the signals a schema is built from, and what it
  never guesses.
- **[Guide]({{< ref "guide/_index.md" >}}):** how templates, defaults, Kubernetes and CRD schemas,
  subcharts and overrides shape the schema.
- **[Reference]({{< ref "reference/_index.md" >}}):** every flag, `helm-schema.yaml`, the output,
  the diagnostics and the cache.
- **[Continuous integration]({{< ref "ci.md" >}}):** keep a committed schema in sync, or generate
  it when packaging.
- **[Troubleshooting]({{< ref "troubleshooting.md" >}}):** a value typed too loosely, rejected,
  required, or a schema too large for Helm.
