{{/*
Container environment. Variables the chart sets itself, because another value decides them:
  HOST, PORT                  fixed; the probes, Service and NetworkPolicy use port 8080
  ENABLE_DISCOVERY_PIPELINE   discovery.mode
  DISCOVERY_FEED_DIR          discovery.feedVolume
  POSTGRES_URI, REDIS_URL     only in bundled mode; otherwise from secretEnv
Call with (dict "root" $ "pipeline" bool).
*/}}
{{- define "astrea.env" -}}
{{- $v := .root.Values -}}
{{- $full := include "astrea.fullname" .root -}}
{{- $secret := $v.secrets.existingSecret -}}
- name: HOST
  value: "0.0.0.0"
- name: PORT
  value: "8080"
- name: ENABLE_DISCOVERY_PIPELINE
  value: {{ .pipeline | quote }}
{{- if $v.discovery.feedVolume }}
- name: DISCOVERY_FEED_DIR
  value: /feeds
{{- end }}
{{- if eq $v.postgres.mode "bundled" }}
- name: BUNDLED_POSTGRES_PASSWORD
  valueFrom:
    secretKeyRef: {name: {{ $secret }}, key: {{ $v.postgres.bundled.passwordKey }}}
- name: POSTGRES_URI
  value: "postgres://astrea:$(BUNDLED_POSTGRES_PASSWORD)@{{ $full }}-postgres:5432/astrea_sda"
{{- end }}
{{- if eq $v.redis.mode "bundled" }}
- name: BUNDLED_REDIS_PASSWORD
  valueFrom:
    secretKeyRef: {name: {{ $secret }}, key: {{ $v.redis.bundled.passwordKey }}}
- name: REDIS_URL
  value: "redis://:$(BUNDLED_REDIS_PASSWORD)@{{ $full }}-redis:6379/0"
{{- end }}
{{- if $secret }}
{{- range $name, $key := $v.secretEnv }}
{{- $skip := or (and (eq $name "POSTGRES_URI") (ne $v.postgres.mode "external")) (and (eq $name "REDIS_URL") (ne $v.redis.mode "external")) }}
{{- if and $key (not $skip) }}
- name: {{ $name }}
  valueFrom:
    secretKeyRef: {name: {{ $secret }}, key: {{ $key }}}
{{- end }}
{{- end }}
{{- range $name, $key := $v.optionalSecretEnv }}
{{- if $key }}
- name: {{ $name }}
  valueFrom:
    secretKeyRef: {name: {{ $secret }}, key: {{ $key }}, optional: true}
{{- end }}
{{- end }}
{{- range $name, $key := $v.secretFiles }}
{{- if $key }}
- name: {{ $name }}
  value: /etc/astrea/secrets/{{ $key }}
{{- end }}
{{- end }}
{{- end }}
{{- if and .pipeline (eq $v.discovery.mode "dedicated") }}
{{- range $name, $value := $v.discovery.podConfig }}
- name: {{ $name }}
  value: {{ $value | quote }}
{{- end }}
{{- end }}
{{- with $v.extraEnv }}
{{ toYaml . }}
{{- end }}
{{- end -}}
