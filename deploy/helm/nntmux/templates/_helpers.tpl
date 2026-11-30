{{- define "nntmux.labels" -}}
app.kubernetes.io/name: {{ .root.Values.name }}
app.kubernetes.io/part-of: {{ .root.Values.name }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end }}

{{- define "nntmux.image" -}}
{{ .Values.image.repository }}:{{ .Values.image.tag }}
{{- end }}

{{- define "nntmux.rustImage" -}}
{{ .Values.rust.image.repository }}:{{ .Values.rust.image.tag }}
{{- end }}

{{- define "nntmux.secretName" -}}
{{- if .Values.existingSecret }}{{ .Values.existingSecret }}{{ else }}{{ .Values.name }}-secret{{ end }}
{{- end }}

{{- define "nntmux.envFrom" -}}
envFrom:
  - configMapRef:
      name: {{ .Values.name }}-config
  - secretRef:
      name: {{ include "nntmux.secretName" . }}
{{- end }}

{{- define "nntmux.volumeMounts" -}}
volumeMounts:
  - name: data
    mountPath: /app/storage
    subPath: storage
  - name: data
    mountPath: /app/public/covers
    subPath: covers
  - name: data
    mountPath: /app/_install
    subPath: install
{{- end }}

{{- define "nntmux.volumes" -}}
volumes:
  - name: data
    persistentVolumeClaim:
      claimName: {{ .Values.pvc.name }}
{{- end }}
