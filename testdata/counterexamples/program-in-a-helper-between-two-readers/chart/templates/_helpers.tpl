{{- define "labels" }}{{ tpl (toYaml .Values.labels) . }}{{ end }}
