{{- define "normalize" -}}
{{- $values := get (dict "doc" .Values | toJson | fromJson) "doc" -}}
{{- $_ := set . "Values" $values -}}
{{- end -}}
