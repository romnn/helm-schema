{{- define "preset" -}}{{- $p := dict "nano" (dict "limits" (dict "cpu" "1")) "micro" (dict "limits" (dict "cpu" "2")) "off" (dict) -}}
{{- if hasKey $p .type -}}
{{- index $p .type | toYaml -}}
{{- else -}}
{{- printf "invalid preset %s" .type | fail -}}
{{- end -}}
{{- end -}}
