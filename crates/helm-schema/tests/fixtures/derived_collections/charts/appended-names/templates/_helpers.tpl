{{- define "secrets" -}}
{{- $s := list }}
{{- range ((.global).p) -}}
{{- if kindIs "map" . -}}{{- $s = append $s .name -}}{{- else -}}{{- $s = append $s . -}}{{- end -}}
{{- end -}}
{{- range .images -}}
{{- range .p -}}
{{- if kindIs "map" . -}}{{- $s = append $s .name -}}{{- else -}}{{- $s = append $s . -}}{{- end -}}
{{- end -}}
{{- end -}}
{{- if (not (empty $s)) -}}
imagePullSecrets:
  {{- range $s | uniq }}
  - name: {{ . }}
  {{- end }}
{{- end }}
{{- end -}}
