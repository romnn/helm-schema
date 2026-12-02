---
title: Guide
description: How templates, defaults, Kubernetes and CRD schemas, subcharts and overrides shape a generated schema.
weight: 5
collapsed: true
---

# Guide

How `helm-schema` turns a chart into a schema, and how to steer it when a chart needs a nudge:

- **[Template analysis]({{< ref "template-analysis.md" >}}):** which values are found, and how `if`,
  `with`, `range`, `eq`, `not` and `or` become schema structure.
- **[Values and defaults]({{< ref "values-and-defaults.md" >}}):** the composed values, types from
  `default` literals, declared defaults, the closed root and required fields.
- **[Kubernetes schemas]({{< ref "kubernetes-schemas.md" >}}):** the Kubernetes version, the
  fallback to older versions, mirrors, working offline and `apiVersion` inference.
- **[CRD schemas]({{< ref "crd-schemas.md" >}}):** the CRD catalog, strict and loose version lookup,
  and schemas you keep yourself.
- **[Subcharts and dependencies]({{< ref "subcharts.md" >}}):** dependencies under `charts/`,
  `global`, and helpers from library charts.
- **[Schema overrides]({{< ref "overrides.md" >}}):** merge hand-written schemas over the generated
  one.
