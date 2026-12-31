-- OUT-OF-BAND MAINTENANCE, read-only. delete_superseded_relay_lists.sh runs
-- this query to find the rows it deletes, and again at the end to check that
-- none is left.
--
-- Since block/buzz#9586, the relay deletes the superseded head of each list it
-- signs: the NIP-43 membership list (kind 13534), the NIP-IA archived list
-- (13535), and NIP-29 group state (39000, 39001, 39002). Before it, the relay
-- soft-deleted that head, so every old copy of these lists is still stored.
-- No relay read returns them. This query finds those old copies.
--
-- A row is a candidate when all of these hold:
--   - its kind is 13534, 13535, 39000, 39001 or 39002, and the relay key
--     (`relay_pubkey`) signed it. Lists that a client signed are kept.
--   - it is soft-deleted (`deleted_at IS NOT NULL`).
--   - its list (community, kind, relay key, channel or none) has a newer row,
--     live or soft-deleted, in the relay's head order (`created_at DESC,
--     id ASC`). So the newest row of every list stays: a live head stays live,
--     and the last head of a deleted channel stays soft-deleted, as #9586
--     leaves it.
--   - no moderation report in its community targets it. A reported row stays,
--     so the report keeps its target content.
-- Only communities that are active and not deleted are read.
--
-- By default it prints one line per community and kind, and a total line:
--   rows             every row of the kind that the relay key signed
--   live_rows        rows with deleted_at NULL
--   deleted_rows     soft-deleted rows
--   candidate_rows   the rows to delete
--   reported_rows    soft-deleted rows below the newest that a report keeps
--   candidate_bytes  pg_column_size of the candidate rows, TOAST included,
--                    index entries not
--   mention_rows     event_mentions rows of the candidate rows
-- After the delete script has run, candidate_rows is 0 on every line.
--
-- With `-v list=1` it prints the candidate rows instead, one per line:
-- community id, created_at, event id (hex) and the row's event_mentions
-- count, ordered by community. The delete script sizes its batches by that
-- count.
--
-- It reads every relay-signed row of these kinds in the scoped communities,
-- and counts each candidate's event_mentions rows. The summary also reads
-- each candidate's TOAST to measure it, so on a large deployment run it on a
-- replica, or scope it with `community_host`. The list reads no TOAST.
--
--   psql -X -v ON_ERROR_STOP=1 -v relay_pubkey=<relay pubkey, 64 hex> \
--     [-v community_host=<community host>] [-v list=1] \
--     -f scripts/maintenance/plan_superseded_relay_list_deletes.sql

\if :{?community_host}
\else
\set community_host ''
\endif

WITH scoped AS (
    SELECT co.id, co.host
    FROM communities co
    WHERE co.deletion_state = 'active' AND co.deleted_at IS NULL
      AND (:'community_host' = '' OR lower(co.host) = lower(:'community_host'))
),
ranked AS (
    SELECT s.host, e.community_id, e.kind, e.created_at, e.id, e.deleted_at,
\if :{?list}
           0 AS bytes,
\else
           -- A whole-row value de-TOASTs the row, so only the summary reads it.
           pg_column_size(e.*) AS bytes,
\endif
           row_number() OVER (
               PARTITION BY e.community_id, e.kind, e.channel_id
               ORDER BY e.created_at DESC, e.id ASC
           ) AS place
    FROM scoped s
    JOIN events e ON e.community_id = s.id
    WHERE e.kind IN (13534, 13535, 39000, 39001, 39002)
      AND e.pubkey = decode(:'relay_pubkey', 'hex')
),
classified AS (
    SELECT r.*,
           r.deleted_at IS NOT NULL AND r.place > 1 AS superseded,
           r.deleted_at IS NOT NULL AND r.place > 1 AND EXISTS (
               SELECT 1 FROM moderation_reports mr
               WHERE mr.community_id = r.community_id AND mr.target_event_id = r.id
           ) AS reported
    FROM ranked r
)
\if :{?list}
SELECT c.community_id, c.created_at, encode(c.id, 'hex') AS id,
       (
           SELECT count(*) FROM event_mentions m
           WHERE m.community_id = c.community_id AND m.event_id = c.id
       ) AS mention_rows
FROM classified c
WHERE c.superseded AND NOT c.reported
ORDER BY c.community_id, c.created_at, c.id;
\else
SELECT host, kind,
       count(*) AS rows,
       count(*) FILTER (WHERE deleted_at IS NULL) AS live_rows,
       count(*) FILTER (WHERE deleted_at IS NOT NULL) AS deleted_rows,
       count(*) FILTER (WHERE superseded AND NOT reported) AS candidate_rows,
       count(*) FILTER (WHERE reported) AS reported_rows,
       coalesce(sum(bytes) FILTER (WHERE superseded AND NOT reported), 0) AS candidate_bytes,
       coalesce(sum((
           SELECT count(*) FROM event_mentions m
           WHERE m.community_id = c.community_id AND m.event_id = c.id
       )) FILTER (WHERE superseded AND NOT reported), 0) AS mention_rows
FROM classified c
GROUP BY GROUPING SETS ((host, kind), ())
ORDER BY host NULLS LAST, kind NULLS LAST;
\endif
