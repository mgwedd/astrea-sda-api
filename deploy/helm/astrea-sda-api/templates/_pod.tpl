{{/*
Pod template shared by the API and the dedicated sync Deployment.
Call with (dict "root" $ "component" "api"|"pipeline" "pipeline" bool "resources" {...}).
*/}}
{{- define "astrea.pod" -}}
{{- $v := .root.Values -}}
{{- $full := include "astrea.fullname" .root -}}
metadata:
  labels:
    {{- include "astrea.labels" . | nindent 4 }}
    {{- with $v.podLabels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  annotations:
    checksum/config: {{ include (print .root.Template.BasePath "/configmap.yaml") .root | sha256sum }}
    {{- with $v.secrets.revision }}
    astrea/secret-revision: {{ . | quote }}
    {{- end }}
    {{- with $v.podAnnotations }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
spec:
  serviceAccountName: {{ include "astrea.serviceAccountName" .root }}
  automountServiceAccountToken: false
  enableServiceLinks: false
  {{- with $v.imagePullSecrets }}
  imagePullSecrets:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $v.priorityClassName }}
  priorityClassName: {{ . }}
  {{- end }}
  terminationGracePeriodSeconds: {{ $v.terminationGracePeriodSeconds }}
  securityContext:
    runAsNonRoot: true
    runAsUser: 10001
    runAsGroup: 10001
    fsGroup: 10001
    fsGroupChangePolicy: OnRootMismatch
    seccompProfile:
      type: RuntimeDefault
  containers:
    - name: api
      image: {{ include "astrea.image" (dict "image" $v.image "tag" .root.Chart.AppVersion) }}
      imagePullPolicy: {{ $v.image.pullPolicy }}
      securityContext:
        {{- include "astrea.containerSecurityContext" . | nindent 8 }}
      ports:
        - name: http
          containerPort: 8080
      envFrom:
        - configMapRef:
            name: {{ $full }}
      env:
        {{- include "astrea.env" . | nindent 8 }}
      {{- /* Startup includes the database migrations: allow 5 minutes. */}}
      startupProbe:
        httpGet: {path: /health, port: http}
        periodSeconds: 5
        failureThreshold: 60
      livenessProbe:
        httpGet: {path: /health, port: http}
        periodSeconds: 15
        timeoutSeconds: 3
        failureThreshold: 4
      readinessProbe:
        httpGet: {path: /ready, port: http}
        periodSeconds: 5
        timeoutSeconds: 3
        failureThreshold: 3
      {{- if gt (int $v.preStopSleepSeconds) 0 }}
      lifecycle:
        preStop:
          sleep:
            seconds: {{ $v.preStopSleepSeconds }}
      {{- end }}
      resources:
        {{- toYaml .resources | nindent 8 }}
      volumeMounts:
        - name: tmp
          mountPath: /tmp
        {{- if $v.secrets.existingSecret }}
        - name: secrets
          mountPath: /etc/astrea/secrets
          readOnly: true
        {{- end }}
        {{- if $v.caCertificates }}
        - name: ca
          mountPath: /etc/astrea/ca
          readOnly: true
        {{- end }}
        {{- if $v.discovery.feedVolume }}
        - name: feeds
          mountPath: /feeds
          readOnly: true
        {{- end }}
  volumes:
    - name: tmp
      emptyDir:
        sizeLimit: 64Mi
    {{- if $v.secrets.existingSecret }}
    - name: secrets
      secret:
        secretName: {{ $v.secrets.existingSecret }}
        defaultMode: 0440
        items:
          {{- range $name, $key := $v.secretFiles }}
          {{- if $key }}
          - {key: {{ $key }}, path: {{ $key }}}
          {{- end }}
          {{- end }}
    {{- end }}
    {{- if $v.caCertificates }}
    - name: ca
      configMap:
        name: {{ $full }}-ca
    {{- end }}
    {{- with $v.discovery.feedVolume }}
    - name: feeds
      {{- toYaml . | nindent 6 }}
    {{- end }}
  {{- if eq .component "api" }}
  topologySpreadConstraints:
    {{- /* Zones are always a preference: a hard rule leaves pods Pending on nodes without the label. */}}
    {{- range $key, $rule := dict "topology.kubernetes.io/zone" "ScheduleAnyway" "kubernetes.io/hostname" $v.topologySpread.whenUnsatisfiable }}
    - maxSkew: 1
      topologyKey: {{ $key }}
      whenUnsatisfiable: {{ $rule }}
      labelSelector:
        matchLabels:
          {{- include "astrea.selectorLabels" $ | nindent 10 }}
      matchLabelKeys: [pod-template-hash]
    {{- end }}
  {{- end }}
  {{- with $v.nodeSelector }}
  nodeSelector:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $v.tolerations }}
  tolerations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $v.affinity }}
  affinity:
    {{- toYaml . | nindent 4 }}
  {{- end }}
{{- end -}}
