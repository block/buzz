//! Media storage, validation, and thumbnail generation for Buzz.
//!
//! Library crate — no Axum dependency for handlers. Axum handlers live in `buzz-relay`.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

pub mod auth;
pub mod bucket_index;
pub mod config;
pub mod error;
pub mod storage;
pub mod thumbnail;
pub mod types;
pub mod upload;
pub mod upload_record;
pub mod validation;

pub use bucket_index::{
    classify_key, fold_bucket_listing, is_tenant_owned_key, sweep_bucket_taxonomy, tenant_prefixes,
    BucketAggregate, BucketSnapshot, CommunityStorage, KeyClass, Page, SweepError,
    TaxonomySweepOutcome,
};
pub use config::{MediaConfig, S3AddressingStyle};
pub use error::{
    classify_body_error, BlossomDenialKind, BodyDeadlineError, BodyErrorKind, MediaError,
};
pub use storage::{
    BlobHeadMeta, BlobMeta, BulkDeleteOutcome, ByteStream, MediaStorage, ObjectVersionEntry,
    ObjectVersionKind, ObjectVersionRef, ObjectVersionsPage,
};
pub use types::BlobDescriptor;
pub use upload::{process_file_upload, process_upload, process_video_upload};
pub use upload_record::{
    parse_port, parse_public_ip, upload_record_key, UploadAttribution, UploadNetworkInfo,
    UploadRecord, UPLOAD_RECORD_VERSION,
};
pub use validation::{looks_like_iso_bmff, serve_inline, validate_video_file, VideoMeta};
