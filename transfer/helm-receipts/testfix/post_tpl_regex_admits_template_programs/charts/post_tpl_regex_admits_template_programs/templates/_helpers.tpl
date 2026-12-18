{{- define "repro.masterGroupName" -}}
{{- $name := tpl (.Values.masterGroupName | default "") . -}}
{{- if regexMatch "^[\\w.-]+$" $name -}}
{{ $name }}
{{- else -}}
{{ required "a valid masterGroupName is required" "" }}
{{- end -}}
{{- end -}}
