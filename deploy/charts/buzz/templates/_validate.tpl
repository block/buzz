{{/*
Hard fail guards. Included from every rendered template so misconfigs
surface at template time regardless of which manifest helm renders first.
*/}}

{{- define "buzz.validate" -}}

{{/* relayUrl is required */}}
{{- if not .Values.relayUrl -}}
  {{- fail "relayUrl is required: set --set relayUrl=wss://your.domain" -}}
{{- end -}}

{{/* Multiple replicas require Redis, whether fixed or autoscaled. */}}
{{- $minimumReplicas := include "buzz.minimumReplicas" . | int -}}
{{- if gt $minimumReplicas 1 -}}
  {{- if and (not .Values.redis.enabled) (not .Values.externalRedis.url) (not .Values.secrets.existingSecret) -}}
    {{- fail (printf "minimum replica count %d requires Redis for buzz-pubsub. Enable redis.enabled=true, set externalRedis.url, or provide secrets.existingSecret with key REDIS_URL." $minimumReplicas) -}}
  {{- end -}}
{{- end -}}

{{/* A restore needs the backup volume claim to read from. */}}
{{- if and (or .Values.backup.create.run .Values.backup.restore.id) (not .Values.backup.enabled) -}}
  {{- fail "backup.create.run and backup.restore.id require backup.enabled=true: their Jobs use the backup volume claim." -}}
{{- end -}}
{{- if and .Values.backup.create.run .Values.backup.restore.id -}}
  {{- fail "set backup.create.run or backup.restore.id, not both: a backup and a restore cannot run together." -}}
{{- end -}}
{{/* The default appVersion image (relay 0.4.0) has no backup command or
     backup routes. */}}
{{- if or .Values.backup.create.run .Values.backup.restore.id (and .Values.backup.enabled .Values.backup.relayAccess) -}}
  {{- if not (or .Values.image.tag .Values.image.digest) -}}
    {{- fail "backup.create.run, backup.restore.id and backup.relayAccess require image.tag or image.digest naming a relay build with backups: the chart's default appVersion image (relay 0.4.0) has none." -}}
  {{- end -}}
{{- end -}}

{{/* The deletion executor always uses Redis for tenant-scoped invalidation. */}}
{{- if .Values.operatorJobs.deletionDrain.enabled -}}
  {{- if and (not .Values.redis.enabled) (not .Values.externalRedis.url) (not .Values.secrets.existingSecret) -}}
    {{- fail "operatorJobs.deletionDrain requires Redis. Enable redis.enabled=true, set externalRedis.url, or provide secrets.existingSecret with key REDIS_URL." -}}
  {{- end -}}
{{- end -}}

{{/* The acceptance probe needs a key the relay admits, so the chart never lets
     it fall back to a new key per run.
     acceptance.tags keys are canonical (see values.schema.json) and can't
     override probe-owned metric tag keys or repeat a key, so one run never
     lands in two populations of the same tag. */}}
{{- if .Values.acceptance.enabled -}}
  {{- if and .Values.acceptance.privateKeySecret.name .Values.acceptance.privateKeyFile -}}
    {{- fail "acceptance: set privateKeySecret.name or privateKeyFile, not both." -}}
  {{- end -}}
  {{- if not (or .Values.acceptance.privateKeySecret.name .Values.acceptance.privateKeyFile) -}}
    {{- fail "acceptance.enabled requires acceptance.privateKeySecret.name or acceptance.privateKeyFile: without a key the probe signs with a new key each run, which a members-only relay refuses and an open relay joins to every auto-join channel." -}}
  {{- end -}}
  {{- $seen := dict -}}
  {{- range .Values.acceptance.tags -}}
    {{- $key := splitList ":" . | first -}}
    {{- if has $key (list "probe_revision" "relay_version" "check" "stage" "result") -}}
      {{- fail (printf "acceptance.tags: %q uses the probe-owned tag key %q." . $key) -}}
    {{- end -}}
    {{- if hasKey $seen $key -}}
      {{- fail (printf "acceptance.tags: tag key %q appears more than once." $key) -}}
    {{- end -}}
    {{- $_ := set $seen $key true -}}
  {{- end -}}
{{- end -}}

{{/* Multiple replicas do NOT require ReadWriteMany git storage.

     Git ref/object state is object-store-backed: every read and write hydrates
     an ephemeral bare repo from S3-compatible storage per request, and writer
     serialization is the object-store pointer CAS
     (docs/git-on-object-storage.md, Inv_NoFork). No persistent git state lives
     on the PVC, so replicas do not need a shared ReadWriteMany volume to agree
     on refs. Repo-name uniqueness — the last shared-state need — now lives in
     Postgres (git_repo_names), not on local disk.

     The prior hard-fail requiring persistence.git.accessMode=ReadWriteMany was
     removed here: its stated reason ("git on-disk state must be shared across
     replicas") is no longer true. Redis (validated above) remains the real
     multi-pod requirement for buzz-pubsub. */}}

{{/* Autoscaling bounds must be coherent. */}}
{{- if .Values.autoscaling.enabled -}}
  {{- if lt (.Values.autoscaling.minReplicas | int) 1 -}}
    {{- fail "autoscaling.minReplicas must be at least 1" -}}
  {{- end -}}
  {{- if lt (.Values.autoscaling.maxReplicas | int) (.Values.autoscaling.minReplicas | int) -}}
    {{- fail "autoscaling.maxReplicas must be greater than or equal to autoscaling.minReplicas" -}}
  {{- end -}}
  {{- if and .Values.autoscaling.websocketMetricEnabled (not .Values.autoscaling.websocketMetricName) -}}
    {{- fail "autoscaling.websocketMetricName is required when WebSocket scaling is enabled" -}}
  {{- end -}}
{{- end -}}

{{/* Owner pubkey required when requireRelayMembership */}}
{{- if .Values.relay.requireRelayMembership -}}
  {{- if not .Values.ownerPubkey -}}
    {{- fail "ownerPubkey is required when relay.requireRelayMembership=true. Set ownerPubkey to the 64-char lowercase hex Nostr pubkey of the relay operator, or set relay.requireRelayMembership=false for an open relay." -}}
  {{- end -}}
{{- end -}}

{{/* ownerPubkey format check */}}
{{- if .Values.ownerPubkey -}}
  {{- if not (regexMatch "^[0-9a-f]{64}$" .Values.ownerPubkey) -}}
    {{- fail (printf "ownerPubkey must be 64 lowercase hex characters (got %d chars; must match ^[0-9a-f]{64}$)." (len .Values.ownerPubkey)) -}}
  {{- end -}}
{{- end -}}

{{/* Pairing relay deployment must have an advertised public URL. */}}
{{- if and .Values.pairingRelay.enabled (not .Values.pairingRelay.url) -}}
  {{- fail "pairingRelay.url is required when pairingRelay.enabled=true" -}}
{{- end -}}

{{/* ingress + httproute mutually exclusive */}}
{{- if and .Values.ingress.enabled .Values.httproute.enabled -}}
  {{- fail "ingress.enabled and httproute.enabled cannot both be true — choose one." -}}
{{- end -}}

{{/* Postgres source must exist somewhere */}}
{{- if not (or .Values.postgresql.enabled .Values.externalPostgresql.url .Values.secrets.existingSecret) -}}
  {{- fail "Postgres source missing: enable postgresql.enabled=true, set externalPostgresql.url, or provide secrets.existingSecret with key DATABASE_URL." -}}
{{- end -}}

{{/* S3 / object-storage source must exist somewhere. With the default
     BUZZ_GIT_CONFORMANCE_PROBE behavior, an unreachable bucket is detected
     before the relay opens its listener; operators can explicitly disable that
     startup gate. */}}
{{- if not (or .Values.minio.enabled .Values.s3.endpoint .Values.secrets.existingSecret) -}}
  {{- fail "S3/object-storage source missing: enable minio.enabled=true (quickstart in-cluster), set s3.endpoint + s3.bucket + credentials, or provide secrets.existingSecret with keys BUZZ_S3_ACCESS_KEY + BUZZ_S3_SECRET_KEY. By default the relay runs a startup S3 conformance probe and exits if storage is unreachable; disabling BUZZ_GIT_CONFORMANCE_PROBE also removes that startup storage check." -}}
{{- end -}}

{{- end -}}
