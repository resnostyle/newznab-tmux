//! NZB writing, ported from `App\Services\Nzb\NzbService` and `ReleaseProcessingService::createNZBs()`.
//!
//! `xml` reproduces libxml's `XMLWriter` output, `format` lays out the document the way PHP
//! does, `store` owns the files on disk, and `create` runs the claim, write and record loop.

pub mod create;
pub mod format;
pub mod store;
pub mod xml;
