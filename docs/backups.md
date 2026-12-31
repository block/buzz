# Backups

`buzz-admin backup` copies a whole relay deployment: the PostgreSQL database
and every stored object in the bucket. Git repositories live in the bucket, so
they come with it; the `/data/git` cache is rebuilt and is not backed up.
Backups need a relay image newer than 0.5.0, whose `buzz-admin` has no `backup` command.

## Commands

All three read `BUZZ_BACKUP_DIR`, a folder with one subfolder per backup.

| Command | What it does |
|---|---|
| `buzz-admin backup create` | With the relay stopped, writes a new backup named by the UTC time, `YYYYMMDDTHHMMSSZ`. |
| `buzz-admin backup verify <id>` | Checks the backup without touching any database or bucket. |
| `buzz-admin backup restore <id>` | Verifies the backup, then restores it into an empty database and an empty bucket. |
| `buzz-admin backup restore <id> --check` | Runs every restore check that needs no database or bucket: integrity, format, the backup's applied migrations against this build, and that `objects/` holds the manifest's `objectCount` files. Writes nothing; exits 0 when the backup can be restored, 2 when refused. |

A refusal exits with status 2; any other failure exits with 5.

**Create** (like restore) refuses while any other session is connected to the database (`--wait <seconds>` waits that long for them to disconnect first), while
a community or user purge is half done, when a migration is recorded as
failed, or when the database's applied migrations aren't exactly this build's.
Two keys that differ only in letter case fail the copy on a case-insensitive
disk; back up to a case-sensitive folder. It writes to `.<id>.partial` and renames it into place only when
the backup is complete, and never replaces an existing id.

**Restore** refuses unless the backup's applied migrations are exactly this
build's, no
other session is connected, the database has no tables and the bucket has no
objects. The database is restored in one transaction. If copying objects then
fails, empty both and run restore again. If the relay uses a read replica, remove `READ_DATABASE_URL` before you restore, because a replica of the old database can serve messages that aren't in the backup. Set it again only when it points to a replica of the restored database that has caught up. Afterwards, set the secrets listed in
the manifest's `keepSeparately` (they are never in a backup) and start the
relay. With OpenSearch, a restored relay must not serve search from the old
index: set search to Postgres (`BUZZ_SEARCH_BACKEND=postgres`, and any live
flag that overrides it) **before** starting the relay, then rebuild the index
with the steps in [OpenSearch search deployment](opensearch-search-deployment.md)
and switch back.

Compose wraps these as `./run.sh backup` and `./run.sh restore <id> [--yes]`.
Compose restore verifies the backup first, then, once confirmed, deletes and
recreates the project's own Postgres, object storage and Redis volumes before
restoring (see `deploy/compose/README.md`). The Helm chart wraps them as
`backup.create.run` and `backup.restore.id` (see its README); there the operator
supplies an empty database and bucket.

## Folder format

A backup is not encrypted. It holds the whole database, including private
messages and the webhook secrets in workflow definitions. `create` makes each
backup folder `0700` before it writes anything into it, so a finished backup
and the folder a killed run leaves are both readable only by the user that
ran it. Keep copies somewhere just as closed.

| File | Contents |
|---|---|
| `manifest.json` | Format version, id, creation time, Buzz build, schema version, `migrationSet` (SHA-256 of the applied migration versions), PostgreSQL and `pg_dump` versions, object count, size, and `keepSeparately`. Its `id` must equal the folder name. |
| `database.dump` | `pg_dump -Fc` of the whole database. |
| `git-repositories.json` | Every repository with its committed manifest digest. |
| `objects/` | Each bucket object at its key, except `probe/` and `pointers/`. |
| `SHA256SUMS` | The SHA-256 of every other file, by relative path. |

Verify checks every checksum, refuses symlinks, files outside the folder and
anything that isn't a regular file, reads the whole dump with
`pg_restore --file=/dev/null` (no database connection, a clean environment
and a timeout), and checks that every repository's pointer, manifest and packs
are present, match their digests and agree.

### Broken repositories

A git repository is broken when the relay's own stored files for it were
already missing or wrong when the backup was taken: a manifest or pack it needs
is absent or doesn't match its digest, its pointer and the committed manifest
are too far apart in its history, or it has neither. Cloning or pushing it
already failed on the original relay; the backup copies that state faithfully.

`verify` fails on a broken repository. `create` and `restore` (and
`restore --check`) instead print a `warning: git repository …` line for each
one and carry on; `create` also lists them in its output's
`brokenRepositories`. A restore brings a broken repository back in the same
state, and every other repository, message and upload works. Damage to the
backup itself — a checksum, a missing or extra file, the manifest, the object
count, the dump, or a `git-repositories.json` that can't be read — still
refuses.

## Deletion lock

A backup or restore holds the PostgreSQL advisory lock `BACKUP_LOCK_KEY`
(`0x6275_7a7a_626b_7570`, `"buzzbkup"`) exclusively. The commands that delete
stored objects — `deletions run` and `drain`, `user-deletions run --delete`
and `media-batches --delete` — hold it shared, taken once their own database
connection is open and before they claim or delete anything. Either side
refuses rather than waits. A connected deletion is itself a session that
create refuses, and create and restore recheck the sessions when they finish
and fail if anything connected meanwhile.

Supported PostgreSQL servers are 16, 17 and 18. `create` and `restore` use
the client matching the server's major (the image installs all three), and
restore refuses a dump made by a newer
`pg_dump` major than the target server.

## Relay admin API

The relay serves backups only when `BUZZ_BACKUP_DIR` is set on it, and mounts
the folder read-only. Every route needs a signed, explicitly granted Operator.

| Route | Answer |
|---|---|
| `GET /backups?cursor=` | `{backups, cursor?}`, newest first, 50 a page. |
| `GET /backups/{id}` | One backup, plus its `manifest` and its latest verify's `findings` (at most 100) and `truncated`. |
| `POST /backups/{id}/verify` | Takes `{requestId}`, a non-nil UUID. Answers `{id, requestId, outcome: "started", replayed, backup}`. |

Each backup has `id`, `createdAt`, `buzzVersion`, `postgresVersion`,
`sizeBytes`, `objectCount`, `location` (relative to the folder) and `verify`:
`{state: never|running|passed|failed, requestId?, startedAt?, finishedAt?,
error?}`.

Refusals use the admin error envelope: 409 `backups_not_configured` when the
variable is unset, 503 `backup_storage_unavailable` when the folder is missing
or unreadable, 404 `backup_not_found`, 409 `backup_verify_running`, and 409
`request_id_reused` when the id was first used for another backup or
operator. A repeated `requestId` replays its first answer, refusals included.

Verify results live in `backup_verifications`, one row per backup, and every
request in `backup_verify_requests`. Because they are in PostgreSQL, a restore
rolls them back. Each relay runs at most one verify at a time, holding a
60-second claim it renews; a relay that dies loses the claim and another takes
the run over. Only the latest claim's generation can record a result.
