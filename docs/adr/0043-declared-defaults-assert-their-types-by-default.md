# 0043. Declared defaults document values by default

Status: Accepted

## Decision

Use `--declared-types=annotate` by default in the CLI and library. A number
and its decimal text can print identically in a command or configuration
file. Rejecting one solely because the chart ships the other refuses a
valid edit. Keep documented names and descriptions in the schema. Helm
supplies the values.

Use `--declared-types=assert` to catch type changes that could matter to
the program reading that text. At an opaque use, check the declared scalar
or list only at its own input path and under its execution guard. Never
infer a demand from a missing observation or an exhausted analysis budget.

Template and resource constraints apply under both settings. The schema
records the choice in [its policy annotation](0040-emitted-schemas-self-identify-their-policy.md).
