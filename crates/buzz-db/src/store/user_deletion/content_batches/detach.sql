-- The batch's erased imported replies ($3, $4) that no surviving reply needs.
-- A reply survives unless this batch deletes it or it is itself one of these
-- replies and not needed. Needed replies also keep their parent and root.
-- $5 names those that a surviving reply without thread metadata needs.
WITH RECURSIVE removed AS MATERIALIZED (
    SELECT decode(row_key->>'id','hex') AS id,(row_key->>'created_at')::timestamptz AS created_at
    FROM content_batch_work WHERE table_name='events' AND batch=$2 AND action='would_delete'
), imported AS MATERIALIZED (
    SELECT i.id,i.created_at,tm.parent_event_id,tm.root_event_id
    FROM UNNEST($3::bytea[],$4::timestamptz[]) AS i(id,created_at)
    JOIN thread_metadata tm ON tm.community_id=$1 AND tm.event_id=i.id
        AND tm.event_created_at=i.created_at
), needed AS (
    SELECT i.id FROM imported i WHERE encode(i.id,'hex')=ANY($5::text[])
      OR EXISTS(SELECT 1 FROM thread_metadata tm WHERE tm.community_id=$1
        AND (tm.parent_event_id=i.id OR tm.root_event_id=i.id)
        AND NOT EXISTS(SELECT 1 FROM removed x WHERE x.id=tm.event_id AND x.created_at=tm.event_created_at)
        AND NOT EXISTS(SELECT 1 FROM imported x WHERE x.id=tm.event_id AND x.created_at=tm.event_created_at))
    UNION
    SELECT ancestor.id FROM needed n JOIN imported child ON child.id=n.id
    JOIN imported ancestor ON ancestor.id IN (child.parent_event_id,child.root_event_id)
)
SELECT i.id FROM imported i WHERE NOT EXISTS(SELECT 1 FROM needed n WHERE n.id=i.id)
