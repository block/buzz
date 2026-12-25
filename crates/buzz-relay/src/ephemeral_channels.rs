//! Archives ephemeral channels whose TTL has run out.

use buzz_db::channel::ReapedEphemeralChannel;
use buzz_db::Scope;

use crate::state::AppState;

/// One reaper tick: keeps the rooms of live Huddles, then archives every
/// channel whose TTL deadline has passed.
///
/// A Huddle's room is an ephemeral channel, and only an event stored in it
/// moves its deadline. Audio is not stored, so a call where nobody writes in
/// the chat would lose its room while people are still talking. Each relay
/// renews the rooms it has audio peers in, whether or not it owns the
/// Huddle, so a room outlives its TTL only while someone is connected.
pub async fn reap(state: &AppState) -> buzz_db::Result<Vec<ReapedEphemeralChannel>> {
    for (community, channel) in state.audio_rooms.occupied() {
        match state
            .db
            .renew_channel_ttl(Scope::Channel(community, channel))
            .await
        {
            Ok(()) => {}
            // Every other room would wait out the same acquire timeout.
            Err(error) if error.is_connection_unavailable() => return Err(error),
            Err(error) => tracing::warn!(
                community_id = %community,
                channel_id = %channel,
                error_kind = %error.kind(),
                "failed to renew a live Huddle room's TTL; retrying next tick"
            ),
        }
    }
    state.db.reap_expired_ephemeral_channels(Scope::Fleet).await
}

#[cfg(test)]
mod postgres_tests {
    use uuid::Uuid;

    use super::*;

    /// A Huddle nobody types in keeps its room past the TTL while someone is
    /// connected, and the room is archived once they have left.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_huddle_room_is_reaped_only_after_its_last_audio_peer_leaves() {
        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("Postgres and Redis must be available");
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to Postgres");
        let community = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("reaper-{}.example", community.as_uuid().simple()))
            .execute(&pool)
            .await
            .expect("seed community");
        sqlx::query(
            "INSERT INTO channels \
                 (id, community_id, name, created_by, ttl_seconds, ttl_deadline) \
             VALUES ($1, $2, 'huddle', $3, 3600, NOW() - interval '1 second')",
        )
        .bind(channel)
        .bind(community.as_uuid())
        .bind([1_u8; 32].as_slice())
        .execute(&pool)
        .await
        .expect("seed an expired Huddle room");

        let room = state.audio_rooms.get_or_create(community, channel);
        let (peer, ..) = room.add_peer("peer".into(), 2).expect("peer joins");
        let reaped = reap(&state).await.expect("reap with a live peer");
        assert!(
            !reaped.iter().any(|row| row.channel_id == channel),
            "a room with a connected peer must not be archived"
        );
        let renewed: bool = sqlx::query_scalar(
            "SELECT archived_at IS NULL AND ttl_deadline > NOW() + interval '59 minutes' \
             FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("read the live room");
        assert!(renewed, "a live room must get a full TTL");

        room.remove_peer(peer).expect("peer leaves");
        sqlx::query(
            "UPDATE channels SET ttl_deadline = NOW() - interval '1 second' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .execute(&pool)
        .await
        .expect("expire the empty room");
        let reaped = reap(&state).await.expect("reap after the call");
        assert!(
            reaped.iter().any(|row| row.channel_id == channel),
            "an empty room must still be archived at its deadline"
        );
    }
}
