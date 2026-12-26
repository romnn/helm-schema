{{- define "image" -}}
{{- if .Values.image.flavour }}
{{ printf "%s:%s-%s" .Values.image.repository (.Values.image.tag | default .Chart.AppVersion) .Values.image.flavour }}
{{- else }}
{{ printf "%s:%s" .Values.image.repository (.Values.image.tag | default .Chart.AppVersion) }}
{{- end }}
{{- end }}
