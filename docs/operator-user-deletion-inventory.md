# Inspect community memberships for user deletion

Inventory and submission select the subject’s current community and channel memberships, plus communities owned by their direct agents. Submission saves that list for deletion and every preview of the request.

## Build and choose a database

```bash
. ./bin/activate-hermit
cargo build -p buzz-admin
```

Set `DATABASE_URL` explicitly. Preview needs SELECT on the source tables used by community discovery. The complete workflow also needs write
access to the `entity_deletion_*` tables. A production read-only account cannot
submit, approve, or checkpoint a run.

For a fresh, disposable local database:

```bash
docker run --detach --name buzz-user-inventory \
  --publish 127.0.0.1:55435:5432 \
  --env POSTGRES_USER=buzz --env POSTGRES_PASSWORD=local-fixture \
  --env POSTGRES_DB=buzz postgres:17-alpine
export PGPASSWORD=local-fixture
export DATABASE_URL=postgres://buzz@127.0.0.1:55435/buzz
# Wait until pg_isready reports accepting connections.
docker exec buzz-user-inventory pg_isready -U buzz -d buzz
./target/debug/buzz-admin migrate
```

Use a different container name and port if those are occupied. A full workflow also needs a configured versioned media store. The examples use Bash and jq.

## Inspect the saved inventory

Use the [operator runbook](operator-user-deletion.md) to run read-only, inspect the saved inventory and verify the selection. A read-only run copies the original request's saved inventory and prints the new preview ID. Inspect that ID for preview results. Approve the original request's digest to run deletion. Matching resubmissions reuse the original inventory and progress.

## Optional: local membership fixture for your key

Run this **only against the disposable container created above**. It creates one
fake community and a channel membership, with no `relay_members` row. This tests
the channel-only discovery path. It does not reproduce your production inventory.
Supply a hex key here (the CLI itself also accepts npub).

```bash
HEX_KEY=<your-64-character-hex-public-key>
docker exec -i buzz-user-inventory psql -X -U buzz -d buzz \
  -v ON_ERROR_STOP=1 -v subject="$HEX_KEY" <<'SQL'
BEGIN;
INSERT INTO communities (id, host)
VALUES ('00000000-0000-0000-0000-000000000101', 'inventory-fixture.example');
INSERT INTO channels (community_id, id, name, created_by)
VALUES ('00000000-0000-0000-0000-000000000101',
        '00000000-0000-0000-0000-000000000102', 'fixture', decode(:'subject', 'hex'));
INSERT INTO channel_members (community_id, channel_id, pubkey)
VALUES ('00000000-0000-0000-0000-000000000101',
        '00000000-0000-0000-0000-000000000102', decode(:'subject', 'hex'));
COMMIT;
SQL
USER_PUBKEY="$HEX_KEY"
```

Now follow the operator runbook. Create the fixture before submitting; a saved request's
inventory is not regenerated on resubmission.

## Discovery and limits

1. Normalize the hex key or npub.
2. Select communities from `relay_members` and active channel memberships (`channel_members.removed_at IS NULL`). Historical messages alone do not select a community.
3. Include communities where a direct agent has the owner role in the same community as its ownership record. Select whole-community deletion only when every owner is the user or one of those agents. An outside co-owner selects participant cleanup.
4. Include archived or deleting communities that meet the same membership rule. Return each community once, ordered by UUID.

Discovery uses one statement snapshot, a 30-second timeout, and a 1,000-community
cap. Errors and oversized results fail rather than return partial inventories.
A failed discovery during submission rolls back the request too.

The saved inventory determines the route for each community on every run and retry. If an outside owner joins after inventory, an exclusively owned community still proceeds to ordinary community deletion after separate approval. Inspect the saved relationship and owner counts for the original decision and the stage history for its outcome.
The standalone `inventory` command uses a read-only transaction and needs no workflow tables or migrations.

The standalone `inventory` command and `submit` use the same selector. A preview copies the saved inventory from its original request. Read-only execution records the ID of each owned
community it would submit. Delete mode submits or reuses the community-deletion
request for independent approval.

A workflow uses the saved version-2 inventory. An unsupported workflow version is rejected before execution. Inspect an existing request to see its saved scope. To resume a preview, pass its preview ID. To resume deletion, pass the original ID.

See [the executor guide](operator-user-deletion-executor.md) for the owned-community completion check and [the preview guide](operator-user-deletion-preview.md) for a full read-only rehearsal.
