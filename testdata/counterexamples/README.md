# Counterexamples

Small charts on which a generated schema once disagreed with Helm, or on which a review proved
that it could. The chart corpus and its saved documents did not contain them. Each stays here so
that the disagreement never returns.

```text
<case>/chart/         the smallest chart that shows it
<case>/accept/*.yaml  values files Helm renders into valid Kubernetes objects
<case>/reject/*.yaml  values files Helm aborts on, or whose render Kubernetes refuses
<case>/lint-open/*.yaml  valid files whose sole known refusal is lint with the generated schema
```

`crates/helm-schema/tests/counterexamples.rs` asks pinned Helm and the bundled Kubernetes schemas
about every values file, and requires both their verdict and the generated schema's to match its
folder.

An accepted file that also passes schema-free lint must still pass lint with the generated
schema installed. Lint may accept a file in `reject/`. Move a file from `lint-open/` to
`accept/` when its refusal is cured. The test fails if the recorded refusal disappears.

To add a case, add its folder in the change that fixes it; no code changes. Name it after the
template shape, shrink the chart as far as the disagreement survives, start each values file with a
comment saying why Helm decides as it does, and add a close neighbour with the opposite verdict,
so that neither accepting nor rejecting everything passes.
