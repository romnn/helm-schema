# Counterexamples

Small charts on which a generated schema once disagreed with Helm, or on which a review proved
that it could. The chart corpus and its saved documents did not contain them. Each stays here so
that the disagreement never returns.

```text
<case>/chart/         the smallest chart that shows it
<case>/accept/*.yaml  values files Helm renders into valid Kubernetes objects
<case>/reject/*.yaml  values files Helm aborts on, or whose render Kubernetes refuses
```

`crates/helm-schema/tests/counterexamples.rs` asks pinned Helm and the bundled Kubernetes schemas
about every values file, and requires both their verdict and the generated schema's to match its
folder.

To add a case, add its folder in the change that fixes it; no code changes. Name it after the
template shape, shrink the chart as far as the disagreement survives, start each values file with a
comment saying why Helm decides as it does, and add a close neighbour with the opposite verdict,
so that neither accepting nor rejecting everything passes.
