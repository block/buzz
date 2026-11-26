//! Authority changes request fresh validation; notifications carry no verdict.
impl crate::state::AppState {
    pub(crate) fn request_livekit_sweep(&self) {
        if let Some(control) = &self.livekit {
            control.request_sweep();
        }
    }
}
