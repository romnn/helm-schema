{{- define "version" -}}
{{- if .Values.version }}
{{- $version := (.Values.oci.enabled | ternary .Values.oci.tag .Values.image.tag) -}}
{{- $version = (.Values.azure.enabled | ternary .Values.azure.tag $version) -}}
{{- if regexMatch "v[0-9]+.[0-9]+.[0-9]+" (default "" $version) }}
{{- if semverCompare "<v3.19.0-0" $version }}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
