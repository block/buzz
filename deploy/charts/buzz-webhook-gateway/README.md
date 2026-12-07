# Buzz webhook gateway

Install one gateway with a dedicated PostgreSQL database. Before installing, create these Kubernetes Secrets in the release namespace.

| Secret (default name) | Keys |
| --- | --- |
| `buzz-webhook-gateway` | `DATABASE_URL` for the runtime login and `BUZZ_WEBHOOK_SECRET_KEYRING`; add `BUZZ_WEBHOOK_SIGNING_KEY` unless a remote signer is configured |
| `buzz-webhook-gateway-migrations` | `DATABASE_URL` for the migration owner |

Create the runtime login first and set `migration.runtimeDatabaseRole` to its name. The pre-install and pre-upgrade Job runs the same image as the Deployment with `--migrate-only`. It applies the schema and grants the runtime login data access. The initial migration expects a fresh database. Both Secrets must exist before the hook runs. See the [gateway configuration](../../../crates/buzz-webhook-gateway/README.md) for the key formats and integration setup.

## Install

The image workflow publishes Linux amd64/arm64 images on relevant pushes to `main`, tagged `sha-<full-commit>`. Choose an image containing the gateway implementation and its migration, and copy its digest from the image workflow summary. The skeleton image does not support this chart.

```sh
helm upgrade --install webhook oci://ghcr.io/block/buzz/charts/buzz-webhook-gateway \
  --version "$CHART_VERSION" --namespace "$NAMESPACE" \
  --set-string migration.runtimeDatabaseRole="$RUNTIME_ROLE" \
  --set-string image.digest="$IMAGE_DIGEST" --wait
```

The default image tag is a placeholder: supply `image.digest` or a published `image.tag` before installing. Set `image.repository` to use a mirror. Use `extraEnv` for optional gateway settings and `serviceAccountName` to select an existing workload identity.

## Connect

The `<release>` ClusterIP Service serves webhook intake and configured owner management routes on port 8080. Preserve the Host header when routing HTTPS requests. Kubernetes uses the same port for `/_liveness` (startup and liveness) and `/_readiness`. Prometheus can scrape `GET /metrics` on port 8080.

## Chart release

Set `version` in `Chart.yaml`, then create a `webhook-chart-vX.Y.Z` tag on the release commit. The chart workflow validates the chart and publishes it to `oci://ghcr.io/block/buzz/charts`. For a manual retry, run the workflow with that tag and version. Chart releases are independent of image releases; select a compatible image explicitly.
