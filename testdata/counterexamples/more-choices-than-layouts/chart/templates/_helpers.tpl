{{- define "volume" -}}
- name: {{ .name }}
{{- if .of.claim }}
  persistentVolumeClaim:
    claimName: {{ .name }}
{{ else }}
{{ if .of.custom }}
{{- toYaml .of.custom | nindent 2 }}
{{ else }}
  emptyDir: {}
{{- end }}
{{- end }}
{{- end }}

{{- define "volumes" -}}
{{ include "volume" (dict "name" "one" "of" .Values.one) }}
{{ include "volume" (dict "name" "two" "of" .Values.two) }}
{{ include "volume" (dict "name" "three" "of" .Values.three) }}
{{ include "volume" (dict "name" "four" "of" .Values.four) }}
{{ include "volume" (dict "name" "five" "of" .Values.five) }}
{{ include "volume" (dict "name" "six" "of" .Values.six) }}
{{- end }}
