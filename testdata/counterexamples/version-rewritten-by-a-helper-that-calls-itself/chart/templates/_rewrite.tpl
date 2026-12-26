{{- define "rewrite" -}}
{{- if .depth }}
{{- include "rewrite" (dict "depth" (sub (int .depth) 1) "version" .version) }}
{{- else }}
{{- $_ := .version.Scan "2.0.0" }}
{{- end }}
{{- end -}}
