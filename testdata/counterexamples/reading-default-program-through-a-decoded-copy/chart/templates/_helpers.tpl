{{- define "copy" }}
{{- $out := dict }}
{{- range $key, $value := . }}{{ $_ := set $out $key $value }}{{ end }}
{{- toYaml $out }}
{{- end }}
