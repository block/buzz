//! [`buzz_core::attention::earns_attention`] in SQL, for the stored-state
//! reads that decide unread and mentions in the database.

use buzz_core::attention::{AGENTS_AUDIENCE, AUDIENCE_TAG};

/// An SQL condition, true when the event whose `tags` column is the
/// expression `tags` earns a person's attention: the same answer as
/// [`buzz_core::attention::earns_attention`]. `tags` must be a trusted column
/// expression, never input.
pub(super) fn earns_attention_sql(tags: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM jsonb_array_elements(
            CASE WHEN jsonb_typeof({tags}) = 'array' THEN {tags} ELSE '[]'::jsonb END) AS tag
            WHERE tag->>0 = '{AUDIENCE_TAG}' AND tag->>1 = '{AGENTS_AUDIENCE}')"
    )
}

/// An SQL condition, true when the author whose pubkey is `pubkey` in
/// community `community` is a person: no verified agent owner is recorded in
/// `users.agent_owner_pubkey`. Uses `NOT EXISTS` rather than an inner join so
/// authors without a `users` row count as people, and `OFFSET 0` so PostgreSQL
/// probes `users_pkey` per distinct author instead of hashing all agents in
/// the community. Both arguments must be trusted SQL expressions, never input.
pub(super) fn is_person_sql(community: &str, pubkey: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM users u \
            WHERE u.community_id = {community} AND u.pubkey = {pubkey} \
                AND u.agent_owner_pubkey IS NOT NULL OFFSET 0)"
    )
}
