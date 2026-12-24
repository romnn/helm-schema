{{- define "render" -}}
{{- $value := typeIs "string" .value | ternary .value (.value | toYaml) -}}
{{- if contains "{{" (toJson .value) -}}
{{- tpl $value .context -}}
{{- else -}}
{{- $value -}}
{{- end -}}
{{- end -}}
{{- define "merged" -}}
{{- $dst := dict -}}
{{- range .values -}}
{{- $dst = include "render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
{{- end -}}
{{ $dst | toYaml }}
{{- end -}}
{{- define "selector" -}}
{{- $labels := default (dict) .labels -}}
{{- merge (pick (include "render" (dict "value" $labels "context" .context) | fromYaml) "app") (dict "release" .context.Release.Name) | toYaml -}}
{{- end -}}
