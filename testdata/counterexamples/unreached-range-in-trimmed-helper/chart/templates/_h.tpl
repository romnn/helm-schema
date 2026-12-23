{{- define "h0" -}}
{{ if .Values.f4 }}tty: true{{ else }}tty: {{ .Values.v3 }}{{ end }}
{{- if .Values.f5 }}
env:
{{- if .Values.f6 }}
- name: C
  {{- if .Values.f7 }}
  value: {{ .Values.v8 }}
  {{- end }}
{{- else if eq (toString .Values.f9) "true" }}
{{- range .Values.v10 }}
{{- end }}
{{- end }}
{{- else }}
stdin: {{ .Values.v11 }}
{{- end }}
{{- end -}}
