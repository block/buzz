//! [`buzz_core::attention::earns_attention`] in SQL, for the stored-state
//! reads that decide unread and mentions in the database.

use buzz_core::attention::{AGENTS_AUDIENCE, AUDIENCE_TAG, IMPORT_SOURCE_TAG};

/// An SQL condition, true when the event whose `tags` column is the
/// expression `tags` earns a person's attention: the same answer as
/// [`buzz_core::attention::earns_attention`]. `tags` must be a trusted column
/// expression, never input.
pub(super) fn earns_attention_sql(tags: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM jsonb_array_elements(
            CASE WHEN jsonb_typeof({tags}) = 'array' THEN {tags} ELSE '[]'::jsonb END) AS tag
            WHERE (tag->>0 = '{AUDIENCE_TAG}' AND tag->>1 = '{AGENTS_AUDIENCE}')
               OR tag->>0 = '{IMPORT_SOURCE_TAG}')"
    )
}

/// An SQL condition, true when the event whose `tags` column is `tags` is not
/// a historically imported message: the same answer as
/// `!buzz_core::attention::is_imported`. `tags` must be a trusted column
/// expression, never input.
pub(super) fn not_imported_sql(tags: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM jsonb_array_elements(
            CASE WHEN jsonb_typeof({tags}) = 'array' THEN {tags} ELSE '[]'::jsonb END) AS tag
            WHERE tag->>0 = '{IMPORT_SOURCE_TAG}')"
    )
}
