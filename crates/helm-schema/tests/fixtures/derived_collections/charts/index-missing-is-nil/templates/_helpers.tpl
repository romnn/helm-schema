{{- define "preset" -}}{{- $p := dict "nano" (dict "limits" (dict "cpu" "1")) "micro" (dict "limits" (dict "cpu" "2")) "off" (dict) -}}
{{- index $p .type | toYaml -}}
{{- end -}}
