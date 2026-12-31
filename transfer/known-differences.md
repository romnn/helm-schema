# Known Helm 4.3.3 differences

## Replica count behind a live serialization loop

In `crates/helm-schema/tests/fixtures/helm_laws/wildcard-sink`, a listener writes a ConfigMap with the complete configuration serialized as a string. A separate range emits a Deployment for each configuration member. With `listeners: [listener]` and `config: {one: "not an integer"}`, Helm emits the Deployment and strict Kubernetes 1.29 rejects `spec.replicas`. The schema accepts the file while a listener is active. It rejects the same member when the list is empty, and accepts integer values and numeric text that decodes as an integer in both cases.

The live test `an_unlowerable_serialized_read_keeps_an_independent_wildcard_sink` records both verdicts. A change that restores the active-listener check should change the schema verdicts in that test.
