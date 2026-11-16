# Buzz — development task runner

set dotenv-load := true

web_dir := "web"

# Opt-in OpenSearch message index. Off by default so Postgres-only work skips
# the extra JVM container. Turn on with `just search=1 relay` / `just search=1 setup`,
# or by uncommenting BUZZ_OPENSEARCH_URL in .env.
search := ""

# List all available tasks
default:
    @just --list

# ─── Dev Environment ─────────────────────────────────────────────────────────

# Install required dev tools via Hermit and create .env (safe to re-run)
bootstrap:
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    # Hermit's bin/ symlinks auto-download pinned tool versions on first use.
    # Running each tool once triggers the download if not already cached.
    echo "Ensuring toolchain via Hermit..."
    cargo --version &
    node --version &
    pnpm --version &
    wait
    if ! command -v docker &>/dev/null; then
        echo "Error: Docker is required but not installed."
        echo "Install it from https://docs.docker.com/get-docker/"
        exit 1
    fi
    if [[ ! -f .env ]]; then
        cp .env.example .env
        echo "Created .env from .env.example — review it before running just relay."
    fi
    ./scripts/ensure-local-relay-key.sh .env

# Start Docker services, run migrations, install web deps
setup: bootstrap
    BUZZ_DEV_SEARCH="{{search}}" ./scripts/dev-setup.sh

# Install git hooks via lefthook (dispatches from the shared .git/hooks dir so all
# linked worktrees inherit the same hooks without a worktree-relative .hooks path)
hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    # Use the Hermit-pinned lefthook (bin/lefthook self-downloads on first use):
    # works with no pre-installed lefthook and guarantees the pinned version
    # rather than whatever happens to be on PATH.
    export PATH="{{justfile_directory()}}/bin:$PATH"
    # --path-format=absolute guarantees an absolute path from every invocation context:
    # without it, --git-common-dir returns ".git" from the main checkout and a
    # relative hooksPath would break linked-worktree dispatch just like .hooks did.
    HOOKS_DIR="$(git rev-parse --path-format=absolute --git-common-dir)/hooks"
    git config --local core.hooksPath "$HOOKS_DIR"
    lefthook install --force

# Wipe development state and recreate a clean environment.
[confirm("This will DELETE all development data. Continue? (y/N)")]
reset:
    ./scripts/dev-reset.sh --yes

# Stop all dev services (keep data)
down:
    docker compose --profile '*' down

# Show dev service status
ps:
    docker compose --profile '*' ps

# Tail all service logs
logs *ARGS:
    docker compose --profile '*' logs -f {{ARGS}}

# ─── Build & Check ───────────────────────────────────────────────────────────

# Build the Rust workspace
build:
    cargo build --workspace

# Build the Rust workspace in release mode
build-release:
    cargo build --workspace --release

# Run repo lint, formatting, and repository policy checks
check: fmt-check clippy sqlx-boundary-check web-check mobile-check security-review-check file-size-check

# Fail when a crate other than buzz-db (and the separate push gateway) depends
# on SQLx, or turns on buzz-db's test-support feature, outside its
# dev-dependencies, and test that check.
sqlx-boundary-check:
    python3 scripts/check-sqlx-boundary.py
    python3 scripts/test-sqlx-boundary.py

# Validate the trusted security-review workflow support and renderer contract.
security-review-check:
    node --check .github/scripts/codex-security-review.js
    node --test .github/scripts/codex-security-review.test.js
    actionlint .github/workflows/codex-security-review.yml

# Run the repository-wide differential file-size ratchet and its policy tests.
# The ratchet inspects only files changed from the merge base, so this stays
# cheap enough to run unconditionally without duplicating path filters.
file-size-check:
    node --test scripts/check-file-sizes-core.test.mjs
    node web/scripts/check-file-sizes.mjs
    node mobile/scripts/check-file-sizes.mjs

# Format all Rust code
fmt:
    cargo fmt --all

# Check formatting without modifying files
fmt-check:
    cargo fmt --all -- --check

# Run clippy with warnings as errors
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Format all code (Rust + Dart)
fmt-all: fmt mobile-fmt

# Fix all formatting and lint issues
fix-all: fmt web-fix mobile-fix

# Ensure the opt-in OpenSearch dev container is running and healthy
_ensure-opensearch:
    #!/usr/bin/env bash
    set -euo pipefail
    os=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-opensearch 2>/dev/null || echo "not_found")
    if [[ "$os" == "healthy" ]]; then
        echo "OpenSearch already healthy"
        exit 0
    fi
    echo "Starting OpenSearch..."
    docker compose --profile search up -d opensearch
    echo -n "Waiting for OpenSearch"
    for i in $(seq 1 60); do
        os=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-opensearch 2>/dev/null || echo "not_found")
        if [[ "$os" == "healthy" ]]; then
            echo " ready"
            exit 0
        fi
        echo -n "."
        sleep 2
    done
    echo " timed out"
    docker logs buzz-opensearch 2>&1 | tail -30 >&2 || true
    exit 1

# Ensure Docker dev services (Postgres, Redis, etc.) are running and healthy
_ensure-services:
    #!/usr/bin/env bash
    set -euo pipefail
    pg=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-postgres 2>/dev/null || echo "not_found")
    redis=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-redis 2>/dev/null || echo "not_found")
    if [[ "$pg" == "healthy" && "$redis" == "healthy" ]]; then
        echo "Services already healthy"
    else
        echo "Starting services..."
        docker compose up -d || true
        echo -n "Waiting for services"
        ready=false
        for i in $(seq 1 40); do
            pg=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-postgres 2>/dev/null || echo "not_found")
            redis=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' buzz-redis 2>/dev/null || echo "not_found")
            if [[ "$pg" == "healthy" && "$redis" == "healthy" ]]; then
                echo " ready"
                ready=true
                break
            fi
            echo -n "."
            sleep 3
        done
        if [[ "$ready" != true ]]; then
            echo " timed out"
            exit 1
        fi
    fi
    want_opensearch=false
    if [[ -n "{{search}}" ]]; then
        want_opensearch=true
    else
        os_url="${BUZZ_OPENSEARCH_URL:-}"
        if [[ -z "$os_url" && -f .env ]]; then
            os_url="$(bash -c 'set -a; source .env >/dev/null 2>&1; printf "%s" "${BUZZ_OPENSEARCH_URL:-}"')"
        fi
        case "${os_url%/}" in
            http://localhost:9200|http://127.0.0.1:9200) want_opensearch=true ;;
        esac
    fi
    if [[ "$want_opensearch" == true ]]; then
        "{{justfile_directory()}}/bin/just" _ensure-opensearch
    fi

# Apply database migrations and seed the local dev community if the dev database is running
_ensure-migrations: _ensure-services
    cargo run -p buzz-admin -- migrate
    ./scripts/seed-local-community.sh

# Run all checks suitable for CI / pre-push (no infra needed)
ci: check test-unit web-build mobile-test

# ─── Test ─────────────────────────────────────────────────────────────────────

# Run all tests (unit + integration)
test:
    ./scripts/run-tests.sh all

# Run unit tests only (no infra needed)
test-unit:
    #!/usr/bin/env bash
    set -euo pipefail
    ./scripts/test-ensure-local-relay-key.sh
    if command -v cargo-nextest &>/dev/null; then
        # Run every non-ignored test across the root workspace under the
        # declarative `unit-ci` profile (.config/nextest.toml). Any new
        # non-ignored #[test] runs in CI automatically without updating a
        # hand-maintained allowlist here.
        cargo nextest run --workspace --profile unit-ci
        # Feature-gated suites that --workspace default features do not cover.
        # buzz-feature-flags is excluded from unit-ci because --workspace
        # unifies rustls `ring` + `aws-lc-rs`, and runs here with LaunchDarkly.
        cargo nextest run -p buzz-core --features http-client
        cargo nextest run -p buzz-feature-flags --features launchdarkly
        cargo nextest run -p buzz-push-gateway --features personal-dev-app-attest
        # Under `--workspace`, `buzz-relay` unifies `buzz-workflow`'s `reqwest`
        # feature; keep checking `buzz-workflow` without `reqwest` so its
        # `#[cfg(not(feature = "reqwest"))]` arms stay compiled in CI.
        cargo check -p buzz-workflow --lib --tests
        # nextest does not run doctests; keep sealed-authority / AdmittedTx
        # compile_fail doctests covered here.
        cargo test -p buzz-auth --doc
        cargo test -p buzz-db --doc
    else
        # Shared Huddle transport, codec, and loopback authentication regressions.
        cargo test -p buzz-audio-client
        ./scripts/run-tests.sh unit
    fi

# Run integration tests only (starts services if needed)
test-integration:
    ./scripts/run-tests.sh integration

# Run PostgreSQL-backed tests (auto-starts Docker services, including OpenSearch,
# matching the CI PostgreSQL lane)
[positional-arguments]
test-postgres *ARGS: _ensure-services
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    export PGHOST="${PGHOST:-localhost}"
    export PGPORT="${PGPORT:-5432}"
    export PGUSER="${PGUSER:-buzz}"
    export PGPASSWORD="${PGPASSWORD:-buzz_dev}"
    export REDIS_URL="${REDIS_URL:-redis://localhost:6379}"
    export BUZZ_POSTGRES_ADMIN_URL="${BUZZ_POSTGRES_ADMIN_URL:-postgres://${PGUSER}:${PGPASSWORD}@${PGHOST}:${PGPORT}/postgres}"
    export BUZZ_TEST_OPENSEARCH_URL="${BUZZ_TEST_OPENSEARCH_URL:-http://localhost:9200}"
    case "${BUZZ_TEST_OPENSEARCH_URL%/}" in
        http://localhost:9200|http://127.0.0.1:9200)
            "{{justfile_directory()}}/bin/just" _ensure-opensearch
            ;;
    esac
    ./scripts/postgres-test-run.sh "$@"

# Run search integration tests (Postgres FTS + OpenSearch; auto-starts Postgres and OpenSearch)
[positional-arguments]
test-search *ARGS:
    "{{justfile_directory()}}/bin/just" test-postgres -p buzz-search --tests "$@"

# Enforce-mode upload/publication/read journey (requires PostgreSQL and Redis).
# Uses the isolated PostgreSQL runner, including CLI edits and the target index.
test-media-access:
    "{{justfile_directory()}}/bin/just" test-postgres -p buzz-relay -p buzz-db --lib -E 'test(/^api::media_access_postgres_tests::/) | test(effective_edit_uses_target_index) | test(historical_edit_preflight)'

# Regenerate the model-capability normative corpus from the production Rust
# resolver. The corpus is a golden snapshot, never hand-edited: this runs the
# `#[ignore]`d writer test in buzz-agent, which serializes `resolve()` over the
# inputs-only question table to scripts/normative-corpus.json. Run this after
# any model-capabilities.json edit, then commit the regenerated file. The
# `corpus_matches_generated_snapshot` gate fails CI if the committed file drifts.
regen-model-corpus:
    cargo test -p buzz-agent --lib model_capabilities::tests::regen_corpus_file -- --ignored --exact

# Real serve->client->inference on this machine (not CI).
mesh-e2e-hardware:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run -p buzz-mesh-smoke --example mesh_serve_client_smoke

# Three isolated node processes: trusted member joins and infers; stranger is rejected.
# Uses temp homes and explicit mesh owner keystores. Never reads the Buzz Keychain.
mesh-e2e-admission:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run -p buzz-mesh-smoke --example mesh_admission_smoke

# Full hardware confidence suite: routing, owner admission, and real agent inference.
mesh-e2e-confidence:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p buzz-agent -p buzz-dev-mcp
    cargo run -p buzz-mesh-smoke --example mesh_serve_client_smoke
    cargo run -p buzz-mesh-smoke --example mesh_admission_smoke
    cargo run -p buzz-mesh-smoke --example mesh_agent_e2e

# ─── Run ──────────────────────────────────────────────────────────────────────

# Start the relay server (auto-starts Docker services if needed)
relay: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    _caller_os_url="${BUZZ_OPENSEARCH_URL-}"
    _caller_os_preview="${BUZZ_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export BUZZ_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export BUZZ_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export BUZZ_OPENSEARCH_URL="${BUZZ_OPENSEARCH_URL:-http://localhost:9200}"
        export BUZZ_OPENSEARCH_PREVIEW="${BUZZ_OPENSEARCH_PREVIEW:-true}"
    fi
    cargo run -p buzz-relay

# Post one root + N replies (and a few reactions) to the local dev relay, for eyeballing long threads
seed-long-thread replies="187":
    ./scripts/seed-long-thread.sh {{replies}}

# Start the relay with the built web UI served from it
relay-web: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    _caller_os_url="${BUZZ_OPENSEARCH_URL-}"
    _caller_os_preview="${BUZZ_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export BUZZ_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export BUZZ_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export BUZZ_OPENSEARCH_URL="${BUZZ_OPENSEARCH_URL:-http://localhost:9200}"
        export BUZZ_OPENSEARCH_PREVIEW="${BUZZ_OPENSEARCH_PREVIEW:-true}"
    fi
    [[ -d node_modules ]] || pnpm install
    pnpm -C web build
    BUZZ_WEB_DIR=./web/dist cargo run -p buzz-relay

# Build and run the private admin dashboard
admin: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    set -o allexport
    source .env
    set +o allexport
    [[ -d node_modules ]] || pnpm install
    pnpm -C admin-web build
    export BUZZ_ADMIN_HOST="${BUZZ_ADMIN_HOST:-admin.localhost:3000}"
    export BUZZ_ADMIN_WEB_DIR="${BUZZ_ADMIN_WEB_DIR:-{{justfile_directory()}}/admin-web/dist}"
    # Default to disabled auth locally: a NIP-07 signer extension can't be
    # assumed in dev. Disabled mode serves every moderation read (reports,
    # feedback, restrictions, community directory, member profiles, any stored
    # message by ID) to anyone who can reach the relay port and refuses writes
    # and staffing, so it binds the relay to 127.0.0.1 (port from .env)
    # unless the mode is exactly nip98: a padded or misspelled value stays
    # local. Override per run with BUZZ_ADMIN_AUTH=nip98 (plus
    # RELAY_OPERATOR_PUBKEYS or RELAY_OWNER_PUBKEY) to exercise the
    # authenticated path; that keeps BUZZ_BIND_ADDR as configured.
    export BUZZ_ADMIN_AUTH="${BUZZ_ADMIN_AUTH:-disabled}"
    if [[ "$BUZZ_ADMIN_AUTH" != nip98 ]]; then
        bind_addr="${BUZZ_BIND_ADDR:-0.0.0.0:3000}"
        relay_port="${bind_addr##*:}"; [[ -n "$relay_port" ]] || relay_port=3000
        export BUZZ_BIND_ADDR="127.0.0.1:${relay_port}"
    fi
    echo "Admin dashboard: http://${BUZZ_ADMIN_HOST}/reports"
    echo "Auth mode: ${BUZZ_ADMIN_AUTH} (set BUZZ_ADMIN_AUTH=nip98 to require a signed operator)"
    echo "Relay bind: ${BUZZ_BIND_ADDR:-0.0.0.0:3000}"
    cargo run -p buzz-relay

# Seed deterministic reports and product feedback for local admin dashboard review
admin-seed: _ensure-migrations
    ./scripts/seed-admin-dashboard.sh

# Run focused relay and browser checks for the admin dashboard
admin-check: fmt-check
    cargo check -p buzz-relay --all-targets
    cargo test -p buzz-relay api::admin
    cargo test -p buzz-relay router::tests
    pnpm -C admin-web check
    pnpm -C admin-web test:e2e

# Start the relay server in release mode
relay-release: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    _caller_os_url="${BUZZ_OPENSEARCH_URL-}"
    _caller_os_preview="${BUZZ_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export BUZZ_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export BUZZ_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export BUZZ_OPENSEARCH_URL="${BUZZ_OPENSEARCH_URL:-http://localhost:9200}"
        export BUZZ_OPENSEARCH_PREVIEW="${BUZZ_OPENSEARCH_PREVIEW:-true}"
    fi
    cargo run -p buzz-relay --release

# ─── Web ─────────────────────────────────────────────────────────────────────

# Run the web frontend dev server (port derived from worktree to avoid collisions)
web:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -d node_modules ]] || pnpm install
    source scripts/instance-env.sh
    export VITE_PORT=$((BUZZ_VITE_PORT + 100))
    export VITE_RELAY_URL="${BUZZ_RELAY_URL}"
    echo "Starting web dev server on port ${VITE_PORT}, relay ${BUZZ_RELAY_URL}"
    cd {{web_dir}}
    pnpm exec vite --port "${VITE_PORT}" --strictPort

# Run web lint and format checks
web-check:
    cd {{web_dir}} && pnpm check

# Fix web lint and format issues
web-fix:
    cd {{web_dir}} && pnpm exec biome check --write .

# Run web TypeScript checks
web-typecheck:
    cd {{web_dir}} && pnpm typecheck

# Build web frontend assets
web-build:
    cd {{web_dir}} && pnpm build

# Run web browser smoke tests
web-e2e-smoke:
    cd {{web_dir}} && pnpm test:e2e:smoke

# ─── Mobile ──────────────────────────────────────────────────────────────────

mobile_dir := "mobile"

# Install mobile Flutter dependencies
mobile-install:
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}} && flutter pub get

# Format all Dart code
mobile-fmt:
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}} && dart format .

# Fix mobile formatting and run analysis
mobile-fix:
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}} && dart format . && flutter analyze

# Run mobile lint and format checks
mobile-check:
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}} && dart format --output=none --set-exit-if-changed . && flutter analyze

# Run mobile tests
mobile-test:
    /bin/bash ./scripts/test-mobile-gateway-recipes.sh
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}} && flutter test
    unset GIT_DIR GIT_WORK_TREE; cd {{mobile_dir}}/packages/buzz_secp256k1 && dart pub get && dart test

# Regenerate the emoji dataset asset from the workspace's emoji-mart install.
# Output is committed — rerun after bumping @emoji-mart/data.
mobile-emoji-data:
    node {{mobile_dir}}/scripts/generate-emoji-data.mjs

# Compile an unsigned Android debug APK (worktree-aware debug identity)
mobile-build-android:
    #!/usr/bin/env bash
    set -euo pipefail
    ./scripts/mobile-worktree-overrides.sh
    set -- build apk --debug --no-pub
    if [[ -n "${BUZZ_PUSH_GATEWAY_URL:-}" ]]; then
        set -- "$@" --dart-define="BUZZ_PUSH_GATEWAY_URL=${BUZZ_PUSH_GATEWAY_URL}"
    fi
    unset GIT_DIR GIT_WORK_TREE
    cd {{mobile_dir}}
    flutter "$@"

# Run the mobile app on iOS simulator (worktree-aware debug identity)
mobile-dev:
    #!/usr/bin/env bash
    set -euo pipefail
    developer_dir="$(xcode-select -p)"
    simulator_app="$developer_dir/../Applications/DeviceHub.app"
    if [[ ! -d "$simulator_app" ]]; then
        simulator_app="$developer_dir/Applications/Simulator.app"
    fi
    # Use the selected Xcode even when another version's app is already running.
    open -a "$simulator_app"
    sleep 3
    ./scripts/mobile-worktree-overrides.sh
    gateway_url="${BUZZ_PUSH_GATEWAY_URL:-}"
    overrides_file="{{mobile_dir}}/ios/Flutter/AppOverrides.xcconfig"
    if [[ -z "$gateway_url" && -f "$overrides_file" ]]; then
        gateway_url="$(sed -nE 's/^[[:space:]]*BUZZ_PUSH_GATEWAY_URL[[:space:]]*=[[:space:]]*(.*[^[:space:]])[[:space:]]*$/\1/p' "$overrides_file" | tail -n 1 | sed 's/\$()//g')"
    fi
    set -- run
    if [[ -n "$gateway_url" ]]; then
        set -- "$@" --dart-define="BUZZ_PUSH_GATEWAY_URL=${gateway_url}"
    fi
    cd {{mobile_dir}}
    unset GIT_DIR GIT_WORK_TREE
    flutter "$@"

# Uninstall stale worktree-suffixed Buzz debug installs (production apps kept)
mobile-clean:
    ./scripts/mobile-worktree-clean.sh

# ─── Database ─────────────────────────────────────────────────────────────────

# Apply database migrations
migrate: _ensure-migrations

# ─── Utilities ────────────────────────────────────────────────────────────────

# Remove build artifacts
clean:
    cargo clean

# Check the Rust workspace compiles without producing binaries
check-compile:
    cargo check --workspace --all-targets

# ─── Release ─────────────────────────────────────────────────────────────────

# Read the current relay version from its crate manifest
get-current-relay-version:
    @grep -m1 '^version = ' crates/buzz-relay/Cargo.toml | sed -E 's/version = "(.*)"/\1/'

# Compute next relay patch version (e.g., 0.3.0 → 0.3.1)
get-next-relay-patch-version:
    @python3 -c "v='$(just get-current-relay-version)'.split('.'); print(f'{v[0]}.{v[1]}.{int(v[2])+1}')"

# Bump the relay crate version and regenerate the lockfile
bump-relay-version version:
    #!/usr/bin/env bash
    set -euo pipefail
    # buzz-relay carries its own `version =` (not version.workspace), so the
    # replace targets the package version line only.
    perl -i -pe 's/^version = ".*"/version = "{{ version }}"/' crates/buzz-relay/Cargo.toml
    cargo update -p buzz-relay
    echo "Bumped buzz-relay to {{ version }} and regenerated Cargo.lock"

# Open or update the relay release PR (ghcr.io/block/buzz image)
release-relay *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    ARG="{{ ARGS }}"
    if [[ -z "$ARG" || "$ARG" == "patch" ]]; then
        VERSION=$(just get-next-relay-patch-version)
    else
        VERSION="$ARG"
    fi
    just _release-pr relay "$VERSION"

# Release-PR engine for the relay. Mobile publishes immutable
# candidate tags directly from remote main instead of using metadata-only PRs.
_release-pr lane version:
    #!/usr/bin/env bash
    set -euo pipefail
    VERSION="{{ version }}"
    if ! echo "$VERSION" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
        echo "Error: '$VERSION' is not valid semver (expected X.Y.Z)"
        exit 1
    fi
    # Lane-specific identifiers. The bump command runs after the branch switch.
    case "{{ lane }}" in
        relay)
            BRANCH_PREFIX="relay-release"
            TAG_FETCH='relay-v*'
            TAG_MATCH='relay-v[0-9]*'
            TAG_EXCLUDE='relay-v*-*'
            TAG_PREFIX="relay-v"
            CHANGELOG="crates/buzz-relay/CHANGELOG.md"
            ADD_FILES=(crates/buzz-relay/Cargo.toml Cargo.lock crates/buzz-relay/CHANGELOG.md)
            LOG_PATHS=(crates/buzz-relay/ crates/buzz-core/ crates/buzz-db/ crates/buzz-auth/ crates/buzz-pubsub/ crates/buzz-search/ crates/buzz-audit/ crates/buzz-media/ crates/buzz-sdk/ crates/buzz-workflow/ crates/buzz-conformance/ migrations/)
            ARTIFACT="Buzz Relay" ;;
        *)
            echo "Error: unknown release lane '{{ lane }}'"
            exit 1 ;;
    esac
    echo "Preparing ${ARTIFACT} release v${VERSION}..."
    # Must run on main with a clean, up-to-date tree.
    CURRENT_BRANCH=$(git symbolic-ref --short HEAD)
    if [[ "$CURRENT_BRANCH" != "main" ]]; then
        echo "Error: must be on main branch (currently on '$CURRENT_BRANCH')"
        exit 1
    fi
    git fetch origin refs/heads/main:refs/remotes/origin/main --no-tags
    # Release tags are remote-owned state; sync only this lane's tags so stale
    # local tags from older histories do not make release preflight fail.
    git fetch origin "+refs/tags/${TAG_FETCH}:refs/tags/${TAG_FETCH}"
    if [[ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]]; then
        echo "Error: local main is not up-to-date with origin/main. Run 'git pull' first."
        exit 1
    fi
    if ! git diff --quiet || ! git diff --cached --quiet; then
        echo "Error: working tree is dirty. Commit or stash changes first."
        exit 1
    fi
    # Switch to the release branch (create, or reset to main if it exists).
    BRANCH="${BRANCH_PREFIX}/${VERSION}"
    if git rev-parse --verify "refs/heads/$BRANCH" >/dev/null 2>&1; then
        echo "Branch '$BRANCH' already exists — resetting to origin/main..."
        git switch "$BRANCH"
        git reset --hard origin/main
    elif git ls-remote --exit-code --heads origin "$BRANCH" >/dev/null 2>&1; then
        echo "Branch '$BRANCH' exists on remote — checking out and resetting to origin/main..."
        git switch -c "$BRANCH" --track "origin/$BRANCH"
        git reset --hard origin/main
    else
        git switch -c "$BRANCH"
    fi
    # Lane-specific bump (the one diverging step).
    case "{{ lane }}" in
        relay)   just bump-relay-version "$VERSION" ;;
    esac
    # Generate the changelog from commits since this lane's last release tag.
    LAST_TAG=$(git describe --tags --abbrev=0 --match "$TAG_MATCH" --exclude "$TAG_EXCLUDE" 2>/dev/null || echo "")
    REPO=$(git remote get-url origin | sed -E 's|.*github\.com[:/]||; s|\.git$||')
    format_log() {
        local range="$1"
        git log "$range" --format="%h %H %s" --no-merges -- "${LOG_PATHS[@]}" | while IFS=' ' read -r short full rest; do
            local pr subject
            pr=$(printf '%s' "$rest" | grep -oE '\(#[0-9]+\)$' | grep -oE '[0-9]+' || true)
            if [[ -n "$pr" ]]; then
                subject=$(printf '%s' "$rest" | sed -E 's/ \(#[0-9]+\)$//')
                printf -- '- %s ([#%s](https://github.com/%s/pull/%s)) ([`%s`](https://github.com/%s/commit/%s))\n' \
                    "$subject" "$pr" "$REPO" "$pr" "$short" "$REPO" "$full"
            else
                printf -- '- %s ([`%s`](https://github.com/%s/commit/%s))\n' \
                    "$rest" "$short" "$REPO" "$full"
            fi
        done
    }
    TMPFILE=$(mktemp)
    {
        echo "# Changelog"
        echo ""
        echo "## ${TAG_PREFIX}${VERSION}"
        echo ""
        if [[ -n "$LAST_TAG" ]]; then
            format_log "${LAST_TAG}..HEAD"
        else
            echo "- Initial release"
        fi
        echo ""
        if [[ -f "$CHANGELOG" ]]; then
            tail -n +2 "$CHANGELOG"
        fi
    } > "$TMPFILE"
    mkdir -p "$(dirname "$CHANGELOG")"
    mv "$TMPFILE" "$CHANGELOG"
    # Commit.
    git add "${ADD_FILES[@]}"
    RELEASE_MSG="chore(release): release ${ARTIFACT} version ${VERSION}"
    if [[ "$(git log -1 --format='%s' 2>/dev/null)" == "$RELEASE_MSG" ]]; then
        git commit --amend --no-edit
    else
        git commit -m "$RELEASE_MSG"
    fi
    # Push and open/update the PR.
    git push --force-with-lease -u origin "$BRANCH"
    PR_BODY="## ${ARTIFACT} release v${VERSION}"$'\n\n'
    if [[ -n "$LAST_TAG" ]]; then
        PR_BODY+="### Changes since ${LAST_TAG}:"$'\n\n'
        CHANGELOG_BODY=$(format_log "${LAST_TAG}..HEAD~1")
        MAX_LOG=62000
        if (( ${#CHANGELOG_BODY} > MAX_LOG )); then
            TRUNCATED=$(printf '%s' "$CHANGELOG_BODY" | awk -v max="$MAX_LOG" \
                'BEGIN{n=0} {line_len=length($0)+1; if(n+line_len>max) exit; n+=line_len; print}')
            SHOWN=$(printf '%s\n' "$TRUNCATED" | grep -c '^-' || true)
            TOTAL=$(printf '%s\n' "$CHANGELOG_BODY" | grep -c '^-' || true)
            SKIPPED=$(( TOTAL - SHOWN ))
            CHANGELOG_BODY="${TRUNCATED}"$'\n'"_… and ${SKIPPED} more commits — [compare ${LAST_TAG}…${TAG_PREFIX}${VERSION}](https://github.com/${REPO}/compare/${LAST_TAG}...${TAG_PREFIX}${VERSION})_"
        fi
        PR_BODY+="${CHANGELOG_BODY}"$'\n\n'
    else
        PR_BODY+="Initial release."$'\n\n'
    fi
    PR_BODY+="**To release:** merge this PR. The tag and build will happen automatically."
    PR_TITLE="chore(release): release ${ARTIFACT} version ${VERSION}"
    EXISTING_PR=$(gh pr list --head "$BRANCH" --json url --jq '.[0].url' 2>/dev/null || true)
    if [[ -n "$EXISTING_PR" ]]; then
        gh pr edit "$BRANCH" --title "$PR_TITLE" --body "$PR_BODY"
        PR_URL="$EXISTING_PR"
        echo ""
        echo "Updated existing release PR: ${PR_URL}"
    else
        PR_URL=$(gh pr create --title "$PR_TITLE" --body "$PR_BODY")
        echo ""
        echo "Release PR opened: ${PR_URL}"
    fi
    echo "Merge it to trigger the release build."

# ─── Agent Harness ────────────────────────────────────────────────────────────

# Run a goose agent connected to a Buzz relay (foreground)
goose relay="ws://localhost:3000" agents="1" heartbeat="0" prompt="" key="$BUZZ_PRIVATE_KEY":
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    source ./scripts/_goose-env.sh "{{relay}}" "{{key}}" "{{agents}}" "{{heartbeat}}" "{{prompt}}"
    exec env "${env_args[@]}" ./target/release/buzz-acp

# Run a goose agent in the background (screen session named 'goose-agent-N')
goose-bg relay="ws://localhost:3000" agents="1" heartbeat="0" prompt="" key="$BUZZ_PRIVATE_KEY":
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    source ./scripts/_goose-env.sh "{{relay}}" "{{key}}" "{{agents}}" "{{heartbeat}}" "{{prompt}}"
    screen -dmS goose-agent-{{agents}} bash -c "$(printf '%q ' env "${env_args[@]}") ./target/release/buzz-acp"
    echo "Agent running in screen session 'goose-agent-{{agents}}'. Attach with: screen -r goose-agent-{{agents}}"

# ─── Benchmarking ─────────────────────────────────────────────────────────────

# Run the Buzz orchestra benchmark — TB defaults to leaderboard-eligible k=5; Buzz task layers default to regression k=1 and workflow k=3. Stands up its own Docker stack; other flags pass to benchmark.py (--dataset/--path, --layer, --include-task, --attempts, --manifest, --dry-run, ...)
benchmark *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    uv run --project benchmarks/harbor-buzz-orchestra/testbed \
        benchmarks/harbor-buzz-orchestra/scripts/benchmark.py {{ARGS}}

# Run the benchmark adapter + testbed gate exactly as CI does (pytest + ruff, pinned ruff from pyproject)
benchmark-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{justfile_directory()}}/benchmarks/harbor-buzz-orchestra"
    # CI installs the dev extra with pip, so pyproject — not uv.lock — decides
    # which ruff lints. Read the pin from there so this recipe cannot drift
    # from the workflow (a floating specifier once meant CI failed on RUF100
    # while the locked local ruff passed).
    ruff_pin="$(grep -oE 'ruff==[0-9.]+' pyproject.toml | head -1 | cut -d= -f3)"
    for project in . testbed; do
        (
            cd "$project"
            echo "── harbor-buzz-orchestra/$project (ruff $ruff_pin)"
            uv run --frozen pytest -q
            uvx "ruff@$ruff_pin" check .
            uvx "ruff@$ruff_pin" format --check .
        )
    done
    # The task verifiers live in the sibling benchmarks/buzz-dataset, so they
    # need the harness config passed explicitly to stay linted.
    echo "── buzz-dataset (ruff $ruff_pin)"
    uvx "ruff@$ruff_pin" check --config pyproject.toml ../buzz-dataset
    uvx "ruff@$ruff_pin" format --check --config pyproject.toml ../buzz-dataset

# Stop the benchmark Docker stack (state and channels are kept)
benchmark-down:
    docker compose --project-name buzz-benchmark down
