-- Remove the reactions and message edits that an old deletion left behind.
--
-- Before relay 0.3.0 a deletion (kind 5 or 9005) and the removal of its target
-- were separate writes. A failure between them stored the deletion and left the
-- target live. Clients still hid it, because the relay also sent the deletion.
-- A later relay stops looking up the deletion of a reaction or edit on channel
-- pages, so run this once before you take that relay:
--
--   psql -X -f scripts/maintenance/remove-deleted-reactions-and-edits.sql
--
-- Every relay, job and rollback target must run relay 0.3.0 or later first. An
-- older one can leave more rows behind after this ends.
--
-- The last line must be 0, the number of rows still to remove. The relay can
-- serve while this runs. It reads all of `events` twice and holds no lock that
-- blocks writes while it does. Each removal commits on its own, so after a
-- failure, such as a lock timeout, run it again. A rerun removes only what is
-- left. The role needs the TEMP privilege on the database.
--
-- It leaves two things alone. A deleted message is already served with its
-- deletion. A community that is being deleted keeps its rows for its own purge;
-- if that deletion is aborted, run this again.

\set ON_ERROR_STOP on
SET lock_timeout = '5s';
-- Both reads grow with `events`. The write statements touch one row each.
SET statement_timeout = 0;
-- One hash join reads each side once. The planner underestimates how many
-- deletions there are, and would otherwise look up every target by itself.
SET enable_nestloop = off;
SET work_mem = '256MB';
-- Each check below must see what committed while it waited for the lock.
SET default_transaction_isolation = 'read committed';

-- The live reactions (kind 7) and edits (kind 40003) that a deletion applies
-- to, each with that deletion, by the rules of the relay. Kind 5 names every
-- valid `e` tag. Kind 9005 names its first one, in its own channel. The relay
-- checked the signer's right to delete a target that it already had. It could
-- not check one that arrived later, so only its own author's deletion applies
-- to that one.
CREATE TEMP VIEW unremoved_targets AS
SELECT DISTINCT target.community_id, target.created_at, target.id, target.kind,
       deletion.created_at AS deletion_created_at, deletion.id AS deletion_id
FROM events AS deletion
CROSS JOIN LATERAL (
    SELECT decode(tag ->> 1, 'hex') AS id
    FROM jsonb_array_elements(deletion.tags) WITH ORDINALITY AS t(tag, n)
    WHERE tag ->> 0 = 'e' AND tag ->> 1 ~ '^[0-9A-Fa-f]{64}$'
    ORDER BY n
    LIMIT CASE WHEN deletion.kind = 9005 THEN 1 END
) AS named
JOIN events AS target
  ON target.community_id = deletion.community_id AND target.id = named.id
JOIN communities AS community ON community.id = deletion.community_id
WHERE deletion.kind IN (5, 9005)
  AND deletion.deleted_at IS NULL
  AND target.kind IN (7, 40003)
  AND target.deleted_at IS NULL
  AND (deletion.kind = 5 OR target.channel_id = deletion.channel_id)
  AND (target.pubkey = deletion.pubkey OR target.received_at <= deletion.received_at)
  AND community.deletion_state = 'active'
  AND community.deleted_at IS NULL;

DO $$
DECLARE
    target RECORD;
    removed RECORD;
    removals BIGINT := 0;
BEGIN
    FOR target IN SELECT * FROM unremoved_targets LOOP
        -- The lock that community deletion takes exclusively. Under it, read
        -- again that the community is active and that the deletion is still
        -- live. Either can change after the view was read.
        PERFORM pg_advisory_xact_lock_shared(
            hashtextextended('buzz-community-deletion:' || target.community_id::text, 0)
        );
        UPDATE events AS e SET deleted_at = now()
        WHERE e.community_id = target.community_id
          AND e.created_at = target.created_at
          AND e.id = target.id
          AND e.deleted_at IS NULL
          AND EXISTS (
              SELECT FROM communities AS c
              WHERE c.id = target.community_id
                AND c.deletion_state = 'active' AND c.deleted_at IS NULL
          )
          AND EXISTS (
              SELECT FROM events AS deletion
              WHERE deletion.community_id = target.community_id
                AND deletion.created_at = target.deletion_created_at
                AND deletion.id = target.deletion_id
                AND deletion.deleted_at IS NULL
          )
        RETURNING e.channel_id, e.tags INTO removed;
        IF FOUND THEN
            removals := removals + 1;
            UPDATE reactions AS r SET removed_at = now()
            WHERE r.community_id = target.community_id
              AND r.reaction_event_id = target.id
              AND r.removed_at IS NULL;
            -- An edit's text is searchable as its message. Index that message
            -- again, if this database has a search index to keep up to date.
            -- The schema of relay 0.3.0 has none, so look for it first.
            IF target.kind = 40003 AND to_regclass('search_index_version') IS NOT NULL THEN
                IF (SELECT is_called FROM search_index_version) THEN
                    INSERT INTO search_outbox (community_id, event_id, event_created_at)
                    SELECT message.community_id, message.id, message.created_at
                    FROM events AS message
                    WHERE message.community_id = target.community_id
                      AND message.channel_id = removed.channel_id
                      AND message.kind IN (9, 40002, 40008, 45001, 45003)
                      AND message.id = (
                          SELECT decode(tag ->> 1, 'hex')
                          FROM jsonb_array_elements(removed.tags) WITH ORDINALITY AS t(tag, n)
                          WHERE tag ->> 0 = 'e' AND tag ->> 1 ~ '^[0-9A-Fa-f]{64}$'
                          ORDER BY n
                          LIMIT 1
                      );
                END IF;
            END IF;
        END IF;
        COMMIT;
    END LOOP;
    RAISE NOTICE 'removed % reactions and edits', removals;
END
$$;

-- Expected result: 0.
SELECT count(*) AS still_to_remove FROM unremoved_targets;
