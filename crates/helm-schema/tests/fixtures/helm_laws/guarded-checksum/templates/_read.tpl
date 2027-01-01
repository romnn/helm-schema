{{- define "read" -}}
{{- $_ := .Values.config.entry.name -}}
{{- if .Values.first }}{{ $_ := set .Values .Values.slot (dict) }}{{ end -}}
{{- if .Values.second }}{{ $_ := set .Values .Values.slot (dict) }}{{ end -}}
{{- if .Values.third }}{{ $_ := set .Values .Values.slot (dict) }}{{ end -}}
{{- end -}}
