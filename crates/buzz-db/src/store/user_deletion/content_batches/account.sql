WITH removed AS MATERIALIZED (
    SELECT tm.*,
        jsonb_path_exists(e.tags, 'strict $[*] ? (@[0] == "audience" && @[1] == "agents")', '{}', true)
            AS agent_audience
    FROM content_batch_work w
    JOIN events e ON e.community_id=$1 AND e.id=decode(w.row_key->>'id','hex')
        AND e.created_at=(w.row_key->>'created_at')::timestamptz AND e.deleted_at IS NULL
    JOIN thread_metadata tm ON tm.community_id=$1 AND tm.event_id=e.id AND tm.event_created_at=e.created_at
    WHERE w.table_name='events' AND w.batch=$2
), direct AS (
    SELECT parent_event_id AS id,count(*)::int AS n FROM removed
    WHERE parent_event_id IS NOT NULL GROUP BY parent_event_id
), descendants AS (
    SELECT root_event_id AS id,count(*)::int AS n FROM removed
    WHERE root_event_id IS NOT NULL GROUP BY root_event_id
), changes AS (
    SELECT COALESCE(d.id,r.id) AS id,COALESCE(d.n,0) AS direct,COALESCE(r.n,0) AS descendants
    FROM direct d FULL JOIN descendants r USING(id)
), agents AS (
    UPDATE thread_agent_reply_counts a
    SET agent_descendant_count=GREATEST(0,a.agent_descendant_count-x.n)
    FROM (SELECT root_event_id AS id,count(*)::int AS n FROM removed
          WHERE root_event_id IS NOT NULL AND agent_audience GROUP BY root_event_id) x
    WHERE a.community_id=$1 AND a.root_event_id=x.id
)
UPDATE thread_metadata tm SET reply_count=GREATEST(0,tm.reply_count-c.direct),
    descendant_count=GREATEST(0,tm.descendant_count-c.descendants)
FROM changes c WHERE tm.community_id=$1 AND tm.event_id=c.id
