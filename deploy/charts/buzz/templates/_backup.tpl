{{/* Backup and restore: a dedicated volume claim and the one-off backup and
     restore Jobs. See README "Backups". */}}

{{/* "true" while backup.create.run or backup.restore.id is set: the relay is
     scaled to zero and only the backup or restore Job runs. */}}
{{- define "buzz.relayStopped" -}}
{{- if or .Values.backup.create.run .Values.backup.restore.id -}}true{{- end -}}
{{- end -}}

{{- define "buzz.backupClaimName" -}}
{{- default (printf "%s-backups" (include "buzz.fullname" .)) .Values.backup.persistence.existingClaim -}}
{{- end -}}

{{/* The volume behind BUZZ_BACKUP_DIR. */}}
{{- define "buzz.backupVolume" -}}
- name: backups
  persistentVolumeClaim:
    claimName: {{ include "buzz.backupClaimName" . }}
{{- end -}}

{{/* A buzz-admin backup pod. .args is the buzz-admin argument list;
     .readOnly mounts the backups read-only. */}}
{{- define "buzz.backupPodSpec" -}}
{{- $root := .root -}}
{{- $b := $root.Values.backup -}}
restartPolicy: Never
serviceAccountName: {{ include "buzz.serviceAccountName" $root }}
automountServiceAccountToken: false
enableServiceLinks: false
securityContext:
  {{- toYaml $root.Values.relay.securityContext | nindent 2 }}
{{- with $root.Values.image.pullSecrets }}
imagePullSecrets:
  {{- toYaml . | nindent 2 }}
{{- end }}
containers:
  - name: {{ .name }}
    image: {{ include "buzz.image" $root }}
    imagePullPolicy: {{ $root.Values.image.pullPolicy }}
    securityContext:
      {{- omit $root.Values.relay.containerSecurityContext "readOnlyRootFilesystem" | toYaml | nindent 6 }}
      readOnlyRootFilesystem: true
    command: ["/usr/local/bin/buzz-admin"]
    # Old relay pods may still be draining when the Job starts; wait out their
    # grace period instead of refusing at once.
    args: {{ toJson (concat .args (list "--wait" (add $root.Values.relay.terminationGracePeriodSeconds 60 | toString))) }}
    env:
      - { name: BUZZ_BACKUP_DIR, value: {{ $b.mountPath | quote }} }
      {{- $s3Endpoint := include "buzz.s3Endpoint" $root }}
      {{- if $s3Endpoint }}
      - { name: BUZZ_S3_ENDPOINT, value: {{ $s3Endpoint | quote }} }
      {{- end }}
      - { name: BUZZ_S3_BUCKET, value: {{ $root.Values.s3.bucket | quote }} }
      - { name: BUZZ_S3_REGION, value: {{ $root.Values.s3.region | quote }} }
      - { name: BUZZ_S3_ADDRESSING_STYLE, value: {{ $root.Values.s3.addressingStyle | quote }} }
      - name: DATABASE_URL
        valueFrom:
          secretKeyRef:
            name: {{ include "buzz.envSecretName" $root }}
            key: DATABASE_URL
      - name: BUZZ_S3_ACCESS_KEY
        valueFrom:
          secretKeyRef:
            name: {{ include "buzz.envSecretName" $root }}
            key: BUZZ_S3_ACCESS_KEY
            optional: true
      - name: BUZZ_S3_SECRET_KEY
        valueFrom:
          secretKeyRef:
            name: {{ include "buzz.envSecretName" $root }}
            key: BUZZ_S3_SECRET_KEY
            optional: true
    volumeMounts:
      - { name: backups, mountPath: {{ $b.mountPath | quote }}, readOnly: {{ .readOnly }} }
    resources:
      {{- toYaml $b.resources | nindent 6 }}
volumes:
  {{- include "buzz.backupVolume" $root | nindent 2 }}
{{- end -}}
