{{- define "merged" -}}
{{- $dst := dict -}}
{{- range .values -}}
{{- $dst = toYaml . | fromYaml | merge $dst -}}
{{- end -}}
{{ $dst | toYaml }}
{{- end -}}
{{- define "match" -}}
{{- $labels := default (dict) .labels -}}
{{ merge (pick ($labels | fromYaml) "app") (dict "app" "x") | toYaml }}
{{- end -}}
