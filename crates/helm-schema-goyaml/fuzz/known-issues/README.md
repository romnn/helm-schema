# Known issues

Inputs here are reproduced fuzz findings that are not port bugs: behaviour that no Go caller can
observe, or a property the checks had stated too strongly. Each was triaged by hand and, where Go
is involved, against goyamlsweep.

> Do not copy these into `seeds/` or `corpus/`. They are documented so that a campaign that finds
> them again recognizes them.

## `chunk-provisional-syntax-before-reader-error.input` (`chunk_invariance`)

The YAML after the 8-byte header is `# ` followed by NUL.
Character steps scan `#` at once and deliver a provisional stream start before the NUL is
rejected. The byte path waits for three bytes to select the encoding, decodes `# ` and NUL
together, rejects the batch and delivers nothing. Both report the same reader error, end and
final merge key, and both retract their provisional syntax.
Go reports no syntax either: `yaml_parser_update_buffer` validates the whole raw window before
the scanner sees a character (`readerc.go:122-203`).
`chunk_invariance` therefore requires only that the byte path's provisional syntax be a prefix of
the character path's when a reader error follows.

The same campaign found a real inconsistency nearby: `push_str_syntax` drained the scanner after a
rejected first character and delivered a stream start that character steps never deliver. That
one contradicted `push_str_syntax`'s documented equality with `step_syntax` and is fixed, with
`push_str_syntax_scans_nothing_before_a_rejected_first_character` in `../src/tests/syntax.rs`.

## `merge-bom-skipped-before-merge.input` (`merge_key`)

Leads of 504 and 505 `a` characters, then `U+FEFF key:` with bare CRs, merged before `vkci`.
The U+FEFF sits in the body, so Go's buffer-head BOM test (`yamlprivateh.go:80-83`) already
skipped `k` in one alignment before the merge point: one reader's key is `key`, the other's `ey`.
At the merge point the U+FEFF is consumed, neither buffer head nor lookahead holds one, and the
phase-free keys agree, because the merge key omits payloads by design.
The readers were therefore never equal except for the phase, and the merge rule makes no claim
about them. `merge_key` compares both readers' results up to the merge point, by finishing a copy
of each there, and checks the rule only where those agree; such cases are counted as
`diverged-before-merge`. A consumer that merges by key must keep payloads per alternative, as it
already does for consumed literals.

## `message-invalid-map-key.input` (Go replay, message only)

`? 7:` is a mapping whose key is itself a mapping. Both readers reject it with the same decode
error kind and line. Go's text is `invalid map key: map[interface {}]interface {}{7:interface
{}(nil)}`: `decode.go` formats the key with `%#v`. The port reports `invalid map key`.
Reproducing `%#v` means porting fmt's Go-syntax rendering of nested `interface{}` maps and
slices, and fmt sorts mixed-type map keys by their `reflect.Type` pointers, an order that depends
on the Go build. The replay reports this class (`yaml/message:invalid_map_key`) without failing,
through `KNOWN_GAPS` in `../tests/conformance.rs`. Acceptance, error kind, line, events and every
value agree.
