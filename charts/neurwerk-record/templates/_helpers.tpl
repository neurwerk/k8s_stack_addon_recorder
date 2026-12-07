{{- define "neurwerk-record.host" -}}
{{- $host := required "frontendStudio.studio.hostname is required" .Values.frontendStudio.studio.hostname -}}
{{- if not (regexMatch `^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$` $host) -}}
{{- fail "expected an exact Studio hostname" -}}
{{- end -}}
{{- $host -}}
{{- end -}}

{{- define "neurwerk-record.podSecurity" -}}
runAsNonRoot: true
runAsUser: 65532
runAsGroup: 65532
seccompProfile: {type: RuntimeDefault}
{{- end -}}

{{- define "neurwerk-record.containerSecurity" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities: {drop: [ALL]}
{{- end -}}
