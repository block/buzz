//! How the gateway reaches a community relay from its bare hostname.
use std::num::NonZeroU16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayScheme {
    Https,
    Http,
    /// Plain HTTP on a non-default port for local development.
    HttpOnPort(NonZeroU16),
}

impl RelayScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            RelayScheme::Https => "https",
            RelayScheme::Http | RelayScheme::HttpOnPort(_) => "http",
        }
    }

    /// The relay's HTTP or WebSocket origin for a bare community hostname.
    pub fn origin(self, host: &str, websocket: bool) -> String {
        let protocol = match (websocket, self) {
            (true, Self::Https) => "wss",
            (true, _) => "ws",
            (false, _) => self.as_str(),
        };
        match self {
            Self::HttpOnPort(port) => format!("{protocol}://{host}:{port}"),
            _ => format!("{protocol}://{host}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_follow_the_scheme_and_port() {
        assert_eq!(
            RelayScheme::Https.origin("example.org", true),
            "wss://example.org"
        );
        assert_eq!(
            RelayScheme::Https.origin("example.org", false),
            "https://example.org"
        );
        assert_eq!(
            RelayScheme::Http.origin("example.org", true),
            "ws://example.org"
        );
        let port = RelayScheme::HttpOnPort(NonZeroU16::new(3000).unwrap());
        assert_eq!(port.origin("localhost", true), "ws://localhost:3000");
        assert_eq!(port.origin("localhost", false), "http://localhost:3000");
    }
}
