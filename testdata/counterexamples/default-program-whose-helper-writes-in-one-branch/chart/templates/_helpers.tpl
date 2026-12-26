{{- define "reads" }}{{ .Release.Name }}{{ end }}
{{- define "writes" }}
{{- if .Values.repair }}{{ $_ := set .Values "account" (dict "create" true) }}{{ end }}
{{- .Release.Name }}
{{- end }}
