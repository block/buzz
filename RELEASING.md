# Releasing Buzz

This repository has one release lane, the relay, which uses release PRs. The
desktop app is released from [block/buzz-app](https://github.com/block/buzz-app)
and the mobile app from [block/buzz-mobile](https://github.com/block/buzz-mobile).

| Lane | Entry point | Artifact |
|------|-------------|----------|
| Relay | `just release-relay` | `ghcr.io/block/buzz` container image |

## Quick Start

```sh
just release-relay
just release-relay 0.4.0
```

---

## How It Works

### Relay

1. **`just release-relay`** runs locally on `main`, creates or updates a
   `relay-release/<version>` PR, bumps `crates/buzz-relay/Cargo.toml`,
   regenerates `Cargo.lock`, and updates the relay changelog.
2. **Merge the PR.** `auto-tag-on-release-pr-merge` pushes
   `relay-v<version>`.
3. **The tag triggers `docker.yml`.** Stable releases update the version
   aliases and `latest`; prereleases do not. Each release also publishes an
   optimized, symbol-bearing image under matching `debug-` tags (for example,
   `debug-0.3.0` and `debug-latest`) for native profiling. The ordinary tags
   remain stripped and are the default for deployments that do not need it.
4. **Update self-host defaults after each stable relay release.** Once
   `ghcr.io/block/buzz:<version>` is available, set the exact tag in
   `deploy/compose/compose.yml`, `deploy/compose/.env.example`, and the
   Compose README. Set `appVersion` in `deploy/charts/buzz/Chart.yaml` to
   the same relay version, bump the chart version, and update the chart
   README's quickstart pin. Merge these changes in one PR so the
   [chart release workflow](deploy/charts/buzz/README.md#releasing) publishes
   the updated chart.

Every push to `main` that changes the image build context continues to
publish the rolling relay `:main` and `:sha-<7>` tags, plus matching
`:debug-main` and `:debug-sha-<7>` variants. Pushes that only touch paths
`.dockerignore` excludes (such as `docs/`) publish
nothing.

---

## Version Sources

| Lane | Release version authority |
|------|---------------------------|
| Relay | `crates/buzz-relay/Cargo.toml` |

`just bump-relay-version <version>` updates the
relay crate and regenerates `Cargo.lock`.

---

## Prerequisites

- **Write access** to the `block/buzz` GitHub repository
- An `origin` remote whose configured URL is the canonical `block/buzz`
  repository
- `gh` CLI authenticated with permission to push the release branch and open
  its pull request
- Release tag ruleset [`14378754`](https://github.com/block/buzz/rules/14378754)
  active for all tags (`~ALL`), with creation, update, deletion, and
  non-fast-forward protections and `buzz-release-bot` as its sole always-bypass
  actor.
- The `buzz-release-bot` App credentials configured for GitHub Actions (relay
  and chart lanes only)
- The following **GitHub Actions variables and secrets** configured for the
  relay release lane:

  | Name | Kind | Purpose |
  |------|------|---------|
  | `BUZZ_RELEASE_TAGGER_CLIENT_ID` | Variable | GitHub App client ID used to create protected release tags |
  | `BUZZ_RELEASE_TAGGER_PRIVATE_KEY` | Secret | GitHub App private key |
