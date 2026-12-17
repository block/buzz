//! Opt-in server-side per-channel historical import from pre-staged S3 archives.
//!
//! Reads per-channel archive objects from operator-configured object storage,
//! transforms messages into relay-signed Nostr events with original timestamps
//! and NIP-10 thread metadata, and persists them in bounded database batches
//! without traversing live WebSocket ingest or fan-out.

pub mod archive;
pub mod slack;
pub mod worker;
