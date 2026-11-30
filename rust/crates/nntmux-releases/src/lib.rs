//! Release naming, ported from `App\Services\ReleaseCleaningService`, and the
//! collection stages of `ProcessReleasesCommand` (stuck cleanup, reconcile, sizing,
//! unwanted deletes).
//! The naming stage only has its database-regex step so far; its predb and request-id
//! lookups and the generic fallbacks are still PHP. Release creation is not ported yet.

pub mod cleanup;
pub mod collections;
pub mod naming;
pub mod nzb;
pub mod reconcile;
pub mod sizing;
pub mod stages;
pub mod unwanted;
