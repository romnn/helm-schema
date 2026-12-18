{{- define "test.podSecurityContext" }}
  {{- $ := last . }}
  {{- $result := dict }}
  {{- range . }}
    {{- if and (hasKey . "securityContexts") (hasKey .securityContexts "pod") .securityContexts.pod }}
      {{- $result = .securityContexts.pod }}
      {{- break }}
    {{- end }}
    {{- if and (hasKey . "securityContext") .securityContext }}
      {{- $result = .securityContext }}
      {{- break }}
    {{- end }}
  {{- end }}
  {{- if $result }}
    {{- toYaml $result | print }}
  {{- else }}
runAsUser: {{ $.uid }}
fsGroup: {{ $.gid }}
  {{- end }}
{{- end }}
{{- define "removeNilFields" -}}
  {{- $newValues := dict -}}
  {{- range $key, $val := . -}}
    {{- if kindIs "map" $val -}}
      {{- $nested := include "removeNilFields" $val | fromYaml -}}
      {{- if gt (len $nested) 0 -}}
        {{- $_ := set $newValues $key $nested -}}
      {{- end -}}
    {{- else if not (kindIs "invalid" $val) -}}
      {{- $_ := set $newValues $key $val -}}
    {{- end -}}
  {{- end -}}
  {{- toYaml $newValues -}}
{{- end -}}
{{- define "workersMergeValues" -}}
  {{- $inputMap := index . 0 -}}
  {{- $overwriteMap := index . 1 -}}
  {{- $sectionName := index . 2 -}}
  {{- $orBoolean := index . 3 -}}
  {{- $outputMap := dict -}}
  {{- $fullOverwrite := list "annotations" "podAnnotations" "securityContext" "resources" "nodeSelector" "affinity" "labels" -}}
  {{- range $key, $val := $inputMap -}}
    {{- if and (hasKey $overwriteMap $key) (has $key $fullOverwrite) -}}
      {{- $_ := set $outputMap $key (get $overwriteMap $key) -}}
    {{- else if and (hasKey $overwriteMap $key) (kindIs "map" $val) -}}
      {{- $nested := include "workersMergeValues" (list $val (get $overwriteMap $key) $key $orBoolean) | fromYaml -}}
      {{- if gt (len $nested) 0 -}}
        {{- $_ := set $outputMap $key $nested -}}
      {{- end -}}
    {{- else if and (hasKey $overwriteMap $key) (not (and (kindIs "slice" (get $overwriteMap $key)) (eq (len (get $overwriteMap $key)) 0))) -}}
      {{- if and (kindIs "bool" $val) (has $sectionName $orBoolean) -}}
        {{- $_ := set $outputMap $key (or $val (get $overwriteMap $key)) -}}
      {{- else -}}
        {{- $_ := set $outputMap $key (get $overwriteMap $key) -}}
      {{- end -}}
    {{- else -}}
      {{- $_ := set $outputMap $key $val -}}
    {{- end -}}
  {{- end -}}
  {{- range $key, $val := $overwriteMap -}}
    {{- if not (hasKey $inputMap $key) -}}
      {{- $_ := set $outputMap $key $val -}}
    {{- end -}}
  {{- end -}}
  {{- toYaml $outputMap -}}
{{- end -}}
