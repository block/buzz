# Buzz webhook gateway

Install one gateway with a dedicated PostgreSQL database. Before installing, create these Kubernetes Secrets in the release namespace.

| Secret (default name) | Keys |
| --- | --- |
| `buzz-webhook-gateway` | `DATABASE_URL` for the runtime login, `BUZZ_WEBHOOK_SIGNING_KEY`, `BUZZ_WEBHOOK_SECRET_KEYRING`, and `BUZZ_WEBHOOK_RELAY_PUBKEYS` |
| `buzz-webhook-gateway-migrations` | `DATABASE_URL` for the migration owner |

Create the runtime login first and set `migration.runtimeDatabaseRole` to its name. The pre-install and pre-upgrade Job runs the same image as the Deployment with `--migrate-only`. It applies the schema and grants the runtime login data access. The initial migration expects a fresh database. Both Secrets must exist before the hook runs. See the [gateway configuration](../../../crates/buzz-webhook-gateway/README.md) for the key formats and integration setup.

## Install

Each successful packaging workflow on `wh-ingress-gw-spike` publishes a Linux amd64/arm64 image tagged `sha-<full-commit>` and a matching OCI chart. Copy the chart version and image digest from the workflow summary.

```sh
helm upgrade --install webhook oci://ghcr.io/block/buzz/charts/buzz-webhook-gateway \
  --version "$CHART_VERSION" --namespace "$NAMESPACE" \
  --set-string migration.runtimeDatabaseRole="$RUNTIME_ROLE" \
  --set-string image.digest="$IMAGE_DIGEST" --wait
```

A packaged chart defaults to its matching image tag. When installing from this directory, supply `image.digest` or `image.tag`. Set `image.repository` to use a mirror. Use `extraEnv` for optional gateway settings and `serviceAccountName` to select an existing workload identity.

## Connect

The `<release>` ClusterIP Service accepts provider traffic on port 8080. Route HTTPS webhook requests to it and preserve the community Host header. The `<release>-private` ClusterIP Service serves management, probes and metrics on port 8081. The default NetworkPolicy permits private-port ingress from pods in the release namespace. Set `networkPolicy.privateFrom` to the Kubernetes peers that need access in your installation. NetworkPolicy enforcement requires a compatible CNI.
