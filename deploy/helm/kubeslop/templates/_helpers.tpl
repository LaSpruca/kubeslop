{{- define "kubeslop.name" -}}
{{- .Release.Name | trunc 50 | trimSuffix "-" -}}
{{- end -}}

{{- define "kubeslop.selector" -}}
app.kubernetes.io/name: kubeslop
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "kubeslop.labels" -}}
{{ include "kubeslop.selector" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "kubeslop.lockedDown" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities: { drop: [ALL] }
{{- end -}}
