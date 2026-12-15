-- ── Membership authority requests (NIP-MA) ────────────────────────────────────
-- One row per kind:9000, 9001, 9021 or 9022 stored as a request in a channel
-- with a membership authority. `after_seq` is the `seq` of the channel's
-- current list when it was stored (0 for none): only a later list can settle
-- it. `decision_id` is the kind:9023 that decided it, NULL while pending.
CREATE TABLE membership_authority_requests (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    request_id BYTEA NOT NULL CHECK (octet_length(request_id) = 32),
    pubkey BYTEA NOT NULL CHECK (octet_length(pubkey) = 32),
    after_seq BIGINT NOT NULL CHECK (after_seq >= 0),
    decision_id BYTEA CHECK (octet_length(decision_id) = 32),
    PRIMARY KEY (community_id, channel_id, request_id)
);

CREATE INDEX membership_authority_requests_pending
    ON membership_authority_requests (community_id, channel_id, pubkey)
    WHERE decision_id IS NULL;

-- The channels a key has requests in (`Db::request_read_channels`).
CREATE INDEX membership_authority_requests_pubkey
    ON membership_authority_requests (community_id, pubkey);

CREATE INDEX membership_authority_requests_decision
    ON membership_authority_requests (community_id, decision_id)
    WHERE decision_id IS NOT NULL;

-- Account deletion finds a request by its event id alone, without the channel.
CREATE INDEX membership_authority_requests_request
    ON membership_authority_requests (community_id, request_id);
