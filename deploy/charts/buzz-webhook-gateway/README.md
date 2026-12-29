# Buzz webhook gateway

Install one gateway with a dedicated PostgreSQL database. Before installing, create these Kubernetes Secrets in the release namespace.

| Secret (default name) | Keys |
| --- | --- |
| `buzz-webhook-gateway` | `DATABASE_URL` for the runtime login and `BUZZ_WEBHOOK_SECRET_KEYRING`; add `BUZZ_WEBHOOK_SIGNING_KEY` unless a remote signer is configured |
| `buzz-webhook-gateway-migrations` | `DATABASE_URL` for the migration owner |

Create the runtime login first and set `migration.runtimeDatabaseRole` to its name. The pre-install and pre-upgrade Job runs the same image as the Deployment with `--migrate-only`. It applies the schema and grants the runtime login data access. The initial migration expects a fresh database. Both Secrets must exist before the hook runs. See the [gateway configuration](../../../crates/buzz-webhook-gateway/README.md) for the key formats and integration setup.

## Install

On relevant pushes to `main`, the image workflow publishes a tested Linux amd64/arm64 image tagged `sha-<full-commit>` and a matching chart versioned `<chart-version>-sha.g<full-commit>`. The image also gets a `main-<UTC commit time>-<short-commit>` tag. Those tags sort by commit time, then by commit SHA if two commits share a second, so deployment tools can use them to find the newest build. Copy the chart version from the workflow summary. Both the gateway and migration Job use that image by default.

```sh
helm upgrade --install webhook oci://ghcr.io/block/buzz/charts/buzz-webhook-gateway \
  --version "$CHART_VERSION" --namespace "$NAMESPACE" \
  --set-string migration.runtimeDatabaseRole="$RUNTIME_ROLE" --wait
```

To pin the image by digest, set `image.digest` to the multi-architecture digest in the workflow summary. For installations from source or from a `webhook-chart-vX.Y.Z` release, supply `image.digest` or a published `image.tag` for a gateway that supports `--migrate-only` and health probes on port 8081. Set `image.repository` to use a mirror. Use `extraEnv` for optional gateway settings and `serviceAccountName` to select an existing workload identity.

## Connect

The `<release>` ClusterIP Service serves webhook intake and configured owner management routes on port 8080. Preserve the Host header when routing HTTPS requests. Kubernetes probes `/_liveness` (startup and liveness) and `/_readiness` on the private container port 8081. Prometheus can scrape `GET /metrics` on that port. It is not exposed by the Service. To allow monitoring ingress, enable `networkPolicy.monitoring` and provide both `namespaceSelector` and `podSelector` match labels for the scraper.

## Tagged chart releases

Set `version` in `Chart.yaml`, then create a `webhook-chart-vX.Y.Z` tag on the release commit. The chart workflow validates the chart and publishes it to `oci://ghcr.io/block/buzz/charts`. For a manual retry, run the workflow with that tag and version. These tagged releases require an explicit image selection.
