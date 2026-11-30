WITH removed AS MATERIALIZED (
    SELECT tm.root_event_id FROM content_batch_work w
    JOIN events e ON e.community_id=$1 AND e.id=decode(w.row_key->>'id','hex')
        AND e.created_at=(w.row_key->>'created_at')::timestamptz AND e.deleted_at IS NULL
    JOIN thread_metadata tm ON tm.community_id=$1 AND tm.event_id=e.id AND tm.event_created_at=e.created_at
    WHERE w.table_name='events' AND w.batch=$2 AND tm.root_event_id IS NOT NULL
        AND jsonb_path_exists(e.tags, 'strict $[*] ? (@[0] == "audience" && @[1] == "agents")', '{}', true)
), changes AS (
    SELECT root_event_id AS id,count(*)::int AS n FROM removed GROUP BY root_event_id
)
UPDATE thread_agent_reply_counts t SET agent_descendant_count=GREATEST(0,t.agent_descendant_count-c.n)
FROM changes c WHERE t.community_id=$1 AND t.root_event_id=c.id
