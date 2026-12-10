//! Allowlisted observations that can cross the shared socket task boundary.
use buzz_ws_client::WsClientError;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Step {
    AcquireLookup,
    ResolveIdentity,
    RequestAssertion,
    DecodeAssertion,
    OpenWebSocket,
    SignRelayAuth,
    Authenticate,
    QueryProfile,
    SignProfileQuery,
}

impl Step {
    pub(crate) fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::AcquireLookup => ("gateway", "acquire_lookup"),
            Self::ResolveIdentity => ("gateway", "resolve_identity"),
            Self::RequestAssertion => ("signer", "request_assertion"),
            Self::DecodeAssertion => ("signer", "decode_assertion"),
            Self::OpenWebSocket => ("relay", "open_websocket"),
            Self::SignRelayAuth => ("signer", "sign_relay_auth"),
            Self::Authenticate => ("relay", "authenticate"),
            Self::SignProfileQuery => ("gateway", "sign_profile_query"),
            Self::QueryProfile => ("relay", "query_source_profile"),
        }
    }

    pub(crate) fn failed(self, category: &'static str) -> LookupFailure {
        LookupFailure {
            step: self,
            category,
            http_status: None,
            content_type: None,
        }
    }

    pub(crate) fn websocket(self, error: WsClientError) -> LookupFailure {
        if let WsClientError::WebSocket(tokio_tungstenite::tungstenite::Error::Http(response)) =
            &error
        {
            return self
                .failed("upgrade_rejected")
                .with_status(response.status().as_u16());
        }
        self.failed(match error {
            WsClientError::Timeout | WsClientError::NoAuthChallenge => "timeout",
            WsClientError::ConnectionClosed => "connection_closed",
            WsClientError::AuthFailed(_)
            | WsClientError::PolicyClose(_)
            | WsClientError::EventRejected(_) => "rejected",
            WsClientError::Url(_) => "invalid_url",
            WsClientError::Json(_) | WsClientError::UnexpectedMessage(_) => "unexpected_message",
            WsClientError::WebSocket(_) => "transport",
            WsClientError::EventBuilder(_) => "invalid_event",
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LookupFailure {
    pub(crate) step: Step,
    pub(crate) category: &'static str,
    pub(crate) http_status: Option<u16>,
    pub(crate) content_type: Option<String>,
}

impl LookupFailure {
    pub(crate) fn with_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }
}
