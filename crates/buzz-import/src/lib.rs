//! Source-agnostic historical channel import wire protocol and converters.
//!
//! By default only the lightweight `wire` module is compiled (zero database,
//! relay, S3, or archive dependencies) so `buzz-relay` depends exclusively on
//! canonical message contracts while CLI and external importers opt into
//! format-specific converters via Cargo features (`slack`, `slack-zip`).

pub mod wire;

#[cfg(feature = "slack")]
pub mod slack;

#[cfg(feature = "slack-zip")]
pub mod slack_zip;

pub use wire::{
    compute_batch_digest, validate_batch_request, validate_start_request, CommitImportBatchRequest,
    CommitImportBatchResponse, ImportAttachment, ImportAuthor, ImportMessage, ImportReaction,
    ImportSessionListResponse, ImportSessionResponse, StartImportSessionRequest, ValidationError,
    MAX_BATCH_BYTES, MAX_BATCH_MESSAGES, MAX_CONTENT_CHARS, PROTOCOL_VERSION,
};
