{{- define "astrea.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* 52 leaves room for the longest suffix ("-pipeline", "-postgres"). */}}
{{- define "astrea.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 52 | trimSuffix "-" -}}
{{- else -}}
{{- $name := include "astrea.name" . -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 52 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 52 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "astrea.selectorLabels" -}}
app.kubernetes.io/name: {{ include "astrea.name" .root }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "astrea.labels" -}}
{{ include "astrea.selectorLabels" . }}
app.kubernetes.io/version: {{ .root.Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .root.Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .root.Chart.Name .root.Chart.Version | replace "+" "_" }}
{{- end -}}

{{- define "astrea.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "astrea.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/* image reference from {registry, repository, tag, digest}; call with (dict "image" . "tag" default) */}}
{{- define "astrea.image" -}}
{{- $i := .image -}}
{{- $ref := $i.repository -}}
{{- if $i.registry -}}{{- $ref = printf "%s/%s" $i.registry $i.repository -}}{{- end -}}
{{- if $i.digest -}}
{{- printf "%s@%s" $ref $i.digest -}}
{{- else -}}
{{- printf "%s:%s" $ref (default .tag $i.tag) -}}
{{- end -}}
{{- end -}}

{{- define "astrea.containerSecurityContext" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities:
  drop: [ALL]
{{- end -}}

{{/* true when the release always has more than one API replica */}}
{{- define "astrea.multiReplica" -}}
{{- if .Values.autoscaling.enabled -}}
{{- if gt (int .Values.autoscaling.minReplicas) 1 -}}true{{- end -}}
{{- else if gt (int .Values.replicaCount) 1 -}}true{{- end -}}
{{- end -}}

{{/* Refuse combinations that would start but misbehave, or never start. */}}
{{- define "astrea.validate" -}}
{{- $v := .Values -}}
{{- $development := has (lower (toString $v.config.ASTREA_ENV)) (list "development" "dev" "test") -}}
{{- $maxReplicas := ternary (int $v.autoscaling.maxReplicas) (int $v.replicaCount) $v.autoscaling.enabled -}}
{{- if and (not $v.secrets.existingSecret) (not $development) -}}
{{- fail "secrets.existingSecret is required unless config.ASTREA_ENV is development" -}}
{{- end -}}
{{- if not $v.secrets.existingSecret -}}
{{- if or (ne $v.postgres.mode "none") (ne $v.redis.mode "none") -}}
{{- fail "postgres.mode and redis.mode other than none read credentials from secrets.existingSecret" -}}
{{- end -}}
{{- end -}}
{{- if and (eq $v.postgres.mode "none") (not $development) (not $v.config.SUPABASE_URL) -}}
{{- fail "postgres.mode=none needs config.SUPABASE_URL: production mode refuses in-memory storage" -}}
{{- end -}}
{{- if and (eq $v.postgres.mode "none") (not $development) (not (index $v.secretEnv "SUPABASE_ANON_KEY")) -}}
{{- fail "postgres.mode=none needs secretEnv.SUPABASE_ANON_KEY. Catalogue writes also need secretEnv.SUPABASE_SERVICE_ROLE_KEY" -}}
{{- end -}}
{{- if not (kindIs "invalid" (index $v.config "SUPABASE_ANON_KEY")) -}}
{{- fail "SUPABASE_ANON_KEY is a credential: put it in secretEnv, not config" -}}
{{- end -}}
{{- if not (kindIs "invalid" (index $v.config "SUPABASE_SERVICE_ROLE_KEY")) -}}
{{- fail "SUPABASE_SERVICE_ROLE_KEY is a credential: put it in secretEnv, not config" -}}
{{- end -}}
{{- $forbidden := list "RATE_LIMIT_TRUST_FORWARDED_FOR" "TRUST_FORWARDED_FOR" -}}
{{- range $src, $pairs := dict "config" $v.config "discovery.config" $v.discovery.config "discovery.podConfig" $v.discovery.podConfig "secretEnv" $v.secretEnv "optionalSecretEnv" $v.optionalSecretEnv "secretFiles" $v.secretFiles -}}
{{- range $name, $value := $pairs -}}
{{- if and (not (kindIs "invalid" $value)) (has $name $forbidden) -}}
{{- fail (printf "%s.%s stops startup: set RATE_LIMIT_TRUSTED_PROXY_HOPS to the number of proxies that append to X-Forwarded-For (0 ignores the header)" $src $name) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- range $item := $v.extraEnv -}}
{{- if has $item.name $forbidden -}}
{{- fail (printf "extraEnv %s stops startup: use RATE_LIMIT_TRUSTED_PROXY_HOPS" $item.name) -}}
{{- end -}}
{{- end -}}
{{- if and (eq $v.postgres.mode "none") (not $v.config.SUPABASE_URL) (or (gt $maxReplicas 1) (eq $v.discovery.mode "dedicated")) -}}
{{- fail "in-memory storage is private to one pod: use replicaCount=1 without autoscaling, and discovery.mode=inline or disabled" -}}
{{- end -}}
{{- if and (eq $v.discovery.mode "inline") (gt $maxReplicas 1) -}}
{{- fail "discovery.mode=inline would run the sync in every replica: use dedicated" -}}
{{- end -}}
{{- if le (int $v.terminationGracePeriodSeconds) (add (int $v.preStopSleepSeconds) (int (default "25" $v.config.SHUTDOWN_GRACE_SECS))) -}}
{{- fail "terminationGracePeriodSeconds must exceed preStopSleepSeconds + config.SHUTDOWN_GRACE_SECS" -}}
{{- end -}}
{{- if and $v.discovery.feedVolume $v.discovery.config.DISCOVERY_FEED_URL -}}
{{- fail "set only one of discovery.feedVolume and discovery.config.DISCOVERY_FEED_URL" -}}
{{- end -}}
{{- if and $v.ingress.enabled (not $v.ingress.hosts) -}}
{{- fail "ingress.enabled needs at least one entry in ingress.hosts" -}}
{{- end -}}
{{- if and $v.httpRoute.enabled (not $v.httpRoute.parentRefs) (not $v.gateway.create) -}}
{{- fail "httpRoute.enabled needs httpRoute.parentRefs or gateway.create" -}}
{{- end -}}
{{- end -}}
