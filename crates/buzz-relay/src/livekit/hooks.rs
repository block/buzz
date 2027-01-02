//! Authority changes request fresh validation. Only a NIP-FI disconnect also
//! carries a verdict, because it may leave no deny to read.
impl crate::state::AppState {
    pub(crate) fn request_livekit_sweep(&self) {
        if let Some(control) = self.livekit.get() {
            control.request_sweep(None);
        }
    }

    /// As above, for a change that can only affect one community's seats.
    pub(crate) fn request_livekit_community_sweep(&self, community: buzz_core::CommunityId) {
        if let Some(control) = self.livekit.get() {
            control.request_sweep(Some(community.as_uuid().as_u128()));
        }
    }

    /// Whether this relay could admit someone to a huddle now.
    pub(crate) fn livekit_ready(&self) -> bool {
        self.livekit
            .get()
            .is_some_and(|control| control.ready().is_ok())
    }

    /// Evict the seats a NIP-FI disconnect closes, even if its deny has passed
    /// or was never stored by the time a sweep reaches them.
    pub(crate) fn close_livekit_seats(
        &self,
        issuer: &str,
        pubkey: &[u8],
        scope: buzz_auth::DenyScope,
    ) {
        self.livekit_closes.add(issuer, pubkey, scope);
        self.request_livekit_sweep();
    }
}
