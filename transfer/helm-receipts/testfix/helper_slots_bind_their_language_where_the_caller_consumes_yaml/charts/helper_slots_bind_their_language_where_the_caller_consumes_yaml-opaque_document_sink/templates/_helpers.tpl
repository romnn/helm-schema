{{- define "chart.casc.podTemplate" -}}
- name: "default"
{{- if .Values.agent.annotations }}
  annotations:
  {{- range $key, $value := .Values.agent.annotations }}
  - key: {{ $key }}
    value: {{ $value | quote }}
  {{- end }}
{{- end }}
  envVars:
  {{- range $var := .Values.agent.envVars }}
  - envVar:
      key: {{ $var.name | quote }}
      value: {{ tpl $var.value $ }}
  {{- end }}
{{- end -}}
{{- define "chart.casc.defaults" -}}
jenkins:
  clouds:
  - kubernetes:
      templates:
      {{- include "chart.casc.podTemplate" . | nindent 8 }}
{{- end -}}
