{{- define "command" -}}
exec {{ .Values.helperKey }}
{{- end -}}
