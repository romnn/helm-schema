{{- define "repro.assertNoLeakedSecrets" -}}
  {{- $sensitiveKeysYaml := `
sensitiveKeys:
- path: ["database", "password"]
- path: ["auth.basic", "password"]
` | fromYaml -}}
  {{- if .Values.assertNoLeakedSecrets -}}
    {{- $ini := index .Values "app.ini" -}}
    {{- range $_, $secret := $sensitiveKeysYaml.sensitiveKeys -}}
      {{- $currentMap := $ini -}}
      {{- $shouldContinue := true -}}
      {{- range $index, $elem := $secret.path -}}
        {{- if and $shouldContinue (hasKey $currentMap $elem) -}}
          {{- if eq (len $secret.path) (add1 $index) -}}
            {{- if not (regexMatch "\\$(?:__(?:env|file|vault))?{[^}]+}" (index $currentMap $elem)) -}}
              {{- fail (printf "Sensitive key '%s' should use variable expansion" (join "." $secret.path)) -}}
            {{- end -}}
          {{- else -}}
            {{- $currentMap = index $currentMap $elem -}}
          {{- end -}}
        {{- else -}}
            {{- $shouldContinue = false -}}
        {{- end -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
