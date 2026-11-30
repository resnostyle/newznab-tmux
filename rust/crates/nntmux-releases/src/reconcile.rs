//! Stage 1b, reconcile incomplete collections: recount parts per binary and files per
//! collection, and promote collections that are complete, or old enough that the files
//! seen are all there will be. Mirrors `ReleaseProcessingService::reconcileIncompleteCollections()`.
//!
//! Stored parts are the authority for binary counts and sizes; binary aggregates are then
//! the authority for collection readiness and filesize. The statements are PHP's, so the
//! results match row for row.

use std::time::Duration;

use nntmux_core::db::is_lock_error;
use sqlx::{AssertSqlSafe, MySqlPool};

use crate::collections::{FileCheck, placeholders, select_ids};

/// `ReleaseProcessingService::MAX_RETRIES`: attempts for one reconcile transaction.
const MAX_ATTEMPTS: u32 = 5;

/// Statuses a reconcile pass looks at, in PHP's order.
const RECONCILE_STATUSES: [FileCheck; 6] = [
    FileCheck::Default,
    FileCheck::CompleteCollection,
    FileCheck::CompleteParts,
    FileCheck::TempComplete,
    FileCheck::ZeroPart,
    FileCheck::LegacyIncomplete,
];

/// `CollectionFileCheckStatus::staleReconcilableValues()`: incomplete statuses that take
/// the stale path once the collection delay passes.
const STALE_STATUSES: &str = "0, 1, 10, 15, 16";

/// What a reconcile run needs from the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileSettings {
    /// `collection_delay_hours`: a collection older than this is stale.
    pub delay_hours: u32,
    /// `CBP_RECONCILE_BATCH_SIZE`: collection ids per page.
    pub batch: usize,
    /// `NN_NZBSPLIT_REQUIRE_COMPLETE_SETS`.
    pub hold_nzbsplit: bool,
}

/// Reconciles every collection in an incomplete status for `group` (or all groups).
/// Returns the number of collections looked at.
pub async fn reconcile_incomplete(
    pool: &MySqlPool,
    group: Option<u32>,
    settings: &ReconcileSettings,
) -> Result<u64, sqlx::Error> {
    let delay = i64::from(settings.delay_hours);
    let complete_parts = FileCheck::CompleteParts.value();

    // CompleteParts first, so rows the stale pass moves there are not reconciled twice.
    let mut processed =
        reconcile_pages(pool, group, settings, "filecheck = ?", &[complete_parts]).await?;

    // Cap the keyset at the newest stale id, so the last page does not scan every young
    // collection to the end of the table. An empty stale backlog skips the pass.
    let max_stale_id = max_stale_id(pool, delay).await?;
    if max_stale_id == 0 {
        return Ok(processed);
    }

    let stale_statuses: Vec<i64> = RECONCILE_STATUSES
        .iter()
        .map(|status| status.value())
        .filter(|value| *value != complete_parts)
        .collect();
    let filter = format!(
        "id <= ? AND filecheck IN ({}) \
         AND (dateadded < NOW() - INTERVAL ? HOUR \
              OR (dateadded IS NULL AND added < NOW() - INTERVAL ? HOUR))",
        placeholders(stale_statuses.len()),
    );
    let mut binds = vec![max_stale_id];
    binds.extend(&stale_statuses);
    binds.extend([delay, delay]);
    processed += reconcile_pages(pool, group, settings, &filter, &binds).await?;
    Ok(processed)
}

/// `countCompleteCollections()`: collections now waiting to be sized.
pub async fn count_complete(pool: &MySqlPool, group: Option<u32>) -> Result<i64, sqlx::Error> {
    let sql = match group {
        Some(_) => "SELECT COUNT(*) FROM collections WHERE filecheck = ? AND groups_id = ?",
        None => "SELECT COUNT(*) FROM collections WHERE filecheck = ?",
    };
    let mut query = sqlx::query_scalar(sql).bind(FileCheck::CompleteParts.value());
    if let Some(group) = group {
        query = query.bind(i64::from(group));
    }
    query.fetch_one(pool).await
}

/// The newest collection id that is already past the delay, or 0 when there is none.
async fn max_stale_id(pool: &MySqlPool, delay: i64) -> Result<i64, sqlx::Error> {
    let by_dateadded: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(MAX(id), 0) AS SIGNED) FROM collections \
         WHERE dateadded < NOW() - INTERVAL ? HOUR",
    )
    .bind(delay)
    .fetch_one(pool)
    .await?;
    let by_added: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(MAX(id), 0) AS SIGNED) FROM collections \
         WHERE dateadded IS NULL AND added < NOW() - INTERVAL ? HOUR",
    )
    .bind(delay)
    .fetch_one(pool)
    .await?;
    Ok(by_dateadded.max(by_added))
}

/// Keyset-pages the collections matching `filter` and reconciles each page.
async fn reconcile_pages(
    pool: &MySqlPool,
    group: Option<u32>,
    settings: &ReconcileSettings,
    filter: &str,
    filter_binds: &[i64],
) -> Result<u64, sqlx::Error> {
    let group_sql = if group.is_some() {
        " AND groups_id = ?"
    } else {
        ""
    };
    let select = format!(
        "SELECT id FROM collections WHERE id > ?{group_sql} AND {filter} ORDER BY id LIMIT {}",
        settings.batch
    );

    let mut processed = 0;
    let mut last_id = 0i64;
    loop {
        let mut binds = vec![last_id];
        if let Some(group) = group {
            binds.push(i64::from(group));
        }
        binds.extend(filter_binds);
        let ids = select_ids(pool, &select, &binds).await?;
        let Some(&last) = ids.last() else {
            break;
        };
        last_id = i64::from(last);
        reconcile_ids(pool, &ids, settings).await?;
        processed += u64::try_from(ids.len()).unwrap_or(u64::MAX);
        if ids.len() < settings.batch {
            break;
        }
    }
    Ok(processed)
}

async fn reconcile_ids(
    pool: &MySqlPool,
    ids: &[u32],
    settings: &ReconcileSettings,
) -> Result<(), sqlx::Error> {
    let mut attempt = 0u32;
    loop {
        match reconcile_once(pool, ids, settings).await {
            Ok(()) => return Ok(()),
            Err(err) if is_lock_error(&err) && attempt + 1 < MAX_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(u64::from(20 * attempt))).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn reconcile_once(
    pool: &MySqlPool,
    ids: &[u32],
    settings: &ReconcileSettings,
) -> Result<(), sqlx::Error> {
    let id_marks = placeholders(ids.len());
    let status_values: Vec<i64> = RECONCILE_STATUSES.iter().map(|s| s.value()).collect();
    let delay = i64::from(settings.delay_hours);
    let complete_parts = FileCheck::CompleteParts.value();
    let hold = nzbsplit_hold_sql(settings.hold_nzbsplit);

    let binaries_sql = format!(
        "UPDATE binaries b \
         LEFT JOIN ( \
            SELECT p.binaries_id, COUNT(*) currentparts, COALESCE(SUM(p.size), 0) partsize \
            FROM parts p INNER JOIN binaries selected ON selected.id = p.binaries_id \
            WHERE selected.collections_id IN ({id_marks}) GROUP BY p.binaries_id \
         ) p ON p.binaries_id = b.id \
         SET b.currentparts = COALESCE(p.currentparts, 0), \
             b.partsize = COALESCE(p.partsize, 0), \
             b.partcheck = CASE WHEN COALESCE(p.currentparts, 0) >= b.totalparts THEN 1 ELSE 0 END \
         WHERE b.collections_id IN ({id_marks})"
    );
    let collections_sql = format!(
        "UPDATE collections c \
         LEFT JOIN ( \
            SELECT b.collections_id, COUNT(*) currentfiles, \
                   COALESCE(SUM(CASE WHEN b.partcheck = 1 THEN 1 ELSE 0 END), 0) completefiles, \
                   COALESCE(SUM(b.partsize), 0) filesize \
            FROM binaries b WHERE b.collections_id IN ({id_marks}) GROUP BY b.collections_id \
         ) a ON a.collections_id = c.id \
         SET c.filesize = COALESCE(a.filesize, 0), \
             c.totalfiles = CASE \
                WHEN COALESCE(c.dateadded, c.added) < NOW() - INTERVAL ? HOUR \
                 AND c.filecheck IN ({STALE_STATUSES}){hold} \
                THEN COALESCE(a.currentfiles, 0) ELSE c.totalfiles END, \
             c.filecheck = CASE \
                WHEN c.totalfiles > 0 \
                 AND COALESCE(a.currentfiles, 0) IN (c.totalfiles, c.totalfiles + 1) \
                 AND COALESCE(a.completefiles, 0) >= c.totalfiles THEN ? \
                WHEN COALESCE(c.dateadded, c.added) < NOW() - INTERVAL ? HOUR \
                 AND c.filecheck IN ({STALE_STATUSES}){hold} THEN ? \
                ELSE c.filecheck END \
         WHERE c.id IN ({id_marks}) AND c.filecheck IN ({})",
        placeholders(status_values.len()),
    );

    let mut tx = pool.begin().await?;

    let mut binaries = sqlx::query(AssertSqlSafe(binaries_sql));
    for id in ids.iter().chain(ids) {
        binaries = binaries.bind(*id);
    }
    binaries.execute(&mut *tx).await?;

    let mut collections = sqlx::query(AssertSqlSafe(collections_sql));
    for id in ids {
        collections = collections.bind(*id);
    }
    collections = collections
        .bind(delay)
        .bind(complete_parts)
        .bind(delay)
        .bind(complete_parts);
    for id in ids {
        collections = collections.bind(*id);
    }
    for status in &status_values {
        collections = collections.bind(*status);
    }
    collections.execute(&mut *tx).await?;

    tx.commit().await
}

/// `nzbSplitHoldSql()`: NZBSPLIT sets carry no PAR2, so a missing volume makes them
/// unusable. Their declared file count is kept instead of being lowered to the files seen.
/// INSTR, not LIKE: `_` is a LIKE wildcard.
fn nzbsplit_hold_sql(enabled: bool) -> &'static str {
    if enabled {
        " AND NOT (INSTR(c.subject, '__NZBSPLIT__') > 0 AND c.totalfiles > 0)"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nzbsplit_hold_only_applies_when_required() {
        assert!(nzbsplit_hold_sql(true).contains("INSTR(c.subject, '__NZBSPLIT__')"));
        assert_eq!(nzbsplit_hold_sql(false), "");
    }

    #[test]
    fn stale_statuses_match_the_php_enum() {
        assert_eq!(STALE_STATUSES, "0, 1, 10, 15, 16");
        let reconcile: Vec<i64> = RECONCILE_STATUSES.iter().map(|s| s.value()).collect();
        assert_eq!(reconcile, vec![0, 1, 2, 15, 16, 10]);
    }
}
