-- ── Membership authority request identity (NIP-MA) ───────────────────────────
-- The id of every event stored as a request in a channel with a membership
-- authority. It outlives the request's row (withdrawn, taken down), so account
-- erasure can still tell the request from an ordinary kind:9000 or 9001 until
-- the event is erased, which removes this row in the same transaction.
CREATE TABLE membership_authority_request_events (
    community_id UUID NOT NULL,
    request_id BYTEA NOT NULL CHECK (octet_length(request_id) = 32),
    PRIMARY KEY (community_id, request_id)
);
