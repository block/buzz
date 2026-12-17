-- Owner rows for communities in which the subject or a direct agent is an owner.
WITH target_owners AS (
    SELECT community_id, false AS via_agent
    FROM relay_members
    WHERE pubkey = $1 AND role = 'owner'
    UNION ALL
    SELECT m.community_id, true AS via_agent
    FROM users a
    JOIN relay_members m ON m.community_id = a.community_id AND m.pubkey = encode(a.pubkey, 'hex')
    WHERE a.agent_owner_pubkey = decode($1, 'hex') AND m.role = 'owner' AND m.pubkey <> $1
)
SELECT t.community_id, bool_or(t.via_agent) AS via_agent,
       bool_or(NOT t.via_agent) AS via_human,
       (SELECT count(*) FROM relay_members m WHERE m.community_id = t.community_id
          AND m.role = 'owner') - count(*) AS other_owners
FROM target_owners t GROUP BY t.community_id
