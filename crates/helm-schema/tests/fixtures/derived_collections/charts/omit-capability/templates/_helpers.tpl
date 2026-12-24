{{- define "openshift" -}}
{{- if .Capabilities.APIVersions.Has "security.openshift.io/v1" -}}
{{- true -}}
{{- end -}}
{{- end -}}
{{- define "render" -}}
{{- $x := .sc -}}
{{- if or (eq .context.Values.adapt "force") (and (eq .context.Values.adapt "auto") (include "openshift" .context)) -}}
{{- $x = omit $x "fsGroup" "runAsUser" -}}
{{- if not .sc.seLinuxOptions -}}
{{- $x = omit $x "seLinuxOptions" -}}
{{- end -}}
{{- end -}}
{{- if $x.privileged -}}
{{- $x = omit $x "capabilities" -}}
{{- end -}}
{{- omit $x "enabled" | toYaml -}}
{{- end -}}
