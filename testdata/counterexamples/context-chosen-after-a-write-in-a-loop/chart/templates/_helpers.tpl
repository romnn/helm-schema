{{- define "context" -}}
{{- $context := .context -}}
{{- if eq .root.Values.adapt "force" -}}
{{- $context = omit $context "fsGroup" "runAsUser" "runAsGroup" -}}
{{- if not .context.seLinuxOptions -}}
{{- $context = omit $context "seLinuxOptions" -}}
{{- end -}}
{{- end -}}
{{- if $context.privileged -}}
{{- $context = omit $context "capabilities" -}}
{{- end -}}
{{- omit $context "enabled" | toYaml -}}
{{- end -}}
