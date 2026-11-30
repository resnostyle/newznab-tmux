//! Collection rows and their deletion, shared by the release stages.
//!
//! Mirrors `App\Enums\CollectionFileCheckStatus` and
//! `CollectionCleanupService::deleteCollectionsAndDescendants()`. A chunk is one
//! transaction; a lock error rolls it back and retries with a growing pause.

use std::time::Duration;

use nntmux_core::db::is_lock_error;
use sqlx::{AssertSqlSafe, MySql, MySqlPool, Transaction};

/// `CollectionCleanupService::LOCK_RETRY_MAX`.
const LOCK_RETRY_MAX: u32 = 5;

/// `ReleaseProcessingService::BATCH_SIZE`: rows selected per cleanup batch.
pub const BATCH_SIZE: usize = 500;

/// `collections.filecheck` values, as in `App\Enums\CollectionFileCheckStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCheck {
    Default = 0,
    CompleteCollection = 1,
    CompleteParts = 2,
    Sized = 3,
    Inserted = 4,
    Delete = 5,
    LegacyIncomplete = 10,
    TempComplete = 15,
    ZeroPart = 16,
    ObfuscatedHold = 17,
}

impl FileCheck {
    #[must_use]
    pub const fn value(self) -> i64 {
        self as i64
    }
}

/// `CollectionFileCheckStatus::stuckCleanupValues()`: the statuses the stuck-collection
/// cleanup deletes once the collection timeout passes.
#[must_use]
pub fn stuck_cleanup_values() -> Vec<i64> {
    [
        FileCheck::Default,
        FileCheck::CompleteCollection,
        FileCheck::LegacyIncomplete,
        FileCheck::TempComplete,
        FileCheck::ZeroPart,
        FileCheck::ObfuscatedHold,
    ]
    .into_iter()
    .map(FileCheck::value)
    .collect()
}

/// Ids selected by `sql`, which must return collection ids as `id`. Each bind is
/// bound positionally; `sql` is built only from fixed fragments and `?` markers.
pub async fn select_ids(
    pool: &MySqlPool,
    sql: &str,
    binds: &[i64],
) -> Result<Vec<u32>, sqlx::Error> {
    let mut query = sqlx::query_scalar::<_, u32>(AssertSqlSafe(sql.to_owned()));
    for value in binds {
        query = query.bind(*value);
    }
    query.fetch_all(pool).await
}

/// Delete collections and their binaries, parts and group links, in chunks of `chunk` ids.
/// Returns the number of collections deleted.
pub async fn delete_collections(
    pool: &MySqlPool,
    ids: &[u32],
    chunk: usize,
) -> Result<u64, sqlx::Error> {
    let mut deleted = 0;
    for part in ids.chunks(chunk.max(1)) {
        deleted += delete_chunk_with_retry(pool, part).await?;
    }
    Ok(deleted)
}

async fn delete_chunk_with_retry(pool: &MySqlPool, ids: &[u32]) -> Result<u64, sqlx::Error> {
    let mut attempt = 0u32;
    loop {
        match delete_chunk(pool, ids).await {
            Ok(deleted) => return Ok(deleted),
            Err(err) if is_lock_error(&err) && attempt + 1 < LOCK_RETRY_MAX => {
                attempt += 1;
                let pause = (20 * attempt).min(500);
                tokio::time::sleep(Duration::from_millis(u64::from(pause))).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn delete_chunk(pool: &MySqlPool, ids: &[u32]) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    execute_in(
        &mut tx,
        "DELETE FROM parts WHERE binaries_id IN (SELECT id FROM binaries WHERE collections_id IN ({ids}))",
        ids,
    )
    .await?;
    execute_in(
        &mut tx,
        "DELETE FROM binaries WHERE collections_id IN ({ids})",
        ids,
    )
    .await?;
    execute_in(
        &mut tx,
        "DELETE FROM collection_groups WHERE collections_id IN ({ids})",
        ids,
    )
    .await?;
    let deleted = execute_in(&mut tx, "DELETE FROM collections WHERE id IN ({ids})", ids).await?;
    tx.commit().await?;
    Ok(deleted)
}

/// Runs `template` with its `{ids}` marker replaced by one `?` per id.
async fn execute_in(
    tx: &mut Transaction<'_, MySql>,
    template: &str,
    ids: &[u32],
) -> Result<u64, sqlx::Error> {
    let sql = template.replace("{ids}", &placeholders(ids.len()));
    let mut query = sqlx::query(AssertSqlSafe(sql));
    for id in ids {
        query = query.bind(*id);
    }
    Ok(query.execute(&mut **tx).await?.rows_affected())
}

/// `?, ?, ?` for `count` values.
#[must_use]
pub fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// `ReleasesRunner::releases()`'s group list: active or backfill groups that have any
/// collection, as `(id, name)`.
pub async fn groups_with_collections(pool: &MySqlPool) -> Result<Vec<(u32, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.id, g.name FROM usenet_groups g \
         WHERE (g.active = 1 OR g.backfill = 1) \
         AND EXISTS (SELECT 1 FROM collections c WHERE c.groups_id = g.id) \
         ORDER BY g.id",
    )
    .fetch_all(pool)
    .await
}
