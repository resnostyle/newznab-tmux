//! Stage 1, stuck collections: delete the incomplete ones nobody has seen for the
//! collection timeout. Mirrors `ReleaseProcessingService::processStuckCollections()`.

use std::time::Duration;

use chrono::{NaiveDateTime, TimeDelta};
use sqlx::{AssertSqlSafe, MySqlPool};

use crate::collections::{BATCH_SIZE, delete_collections, placeholders, stuck_cleanup_values};

/// `ReleaseProcessingService::calculateStuckCollectionsCutoff()`: the timeout counted
/// back from the last binaries run, or from `now` when there has been none.
#[must_use]
pub fn stuck_cutoff(
    last_binary_run: Option<NaiveDateTime>,
    now: NaiveDateTime,
    timeout_hours: u32,
) -> NaiveDateTime {
    last_binary_run.unwrap_or(now) - TimeDelta::hours(i64::from(timeout_hours))
}

/// Deletes stuck collections for `group` (or all groups) in batches. Returns the count deleted.
pub async fn delete_stuck_collections(
    pool: &MySqlPool,
    group: Option<u32>,
    cutoff: NaiveDateTime,
    chunk: usize,
) -> Result<u64, sqlx::Error> {
    let statuses = stuck_cleanup_values();
    let mut total = 0;
    loop {
        let ids = select_stuck_batch(pool, &statuses, group, cutoff).await?;
        if ids.is_empty() {
            break;
        }
        let affected = delete_collections(pool, &ids, chunk).await?;
        total += affected;
        if usize::try_from(affected).unwrap_or(usize::MAX) < BATCH_SIZE {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(total)
}

async fn select_stuck_batch(
    pool: &MySqlPool,
    statuses: &[i64],
    group: Option<u32>,
    cutoff: NaiveDateTime,
) -> Result<Vec<u32>, sqlx::Error> {
    // Sargable form of COALESCE(last_seen_at, dateadded, added) < cutoff.
    let group_sql = if group.is_some() {
        " AND groups_id = ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id FROM collections WHERE filecheck IN ({}) \
         AND (last_seen_at < ? OR (last_seen_at IS NULL \
         AND (dateadded < ? OR (dateadded IS NULL AND added < ?)))){group_sql} LIMIT {BATCH_SIZE}",
        placeholders(statuses.len()),
    );
    let mut query = sqlx::query_scalar::<_, u32>(AssertSqlSafe(sql));
    for status in statuses {
        query = query.bind(*status);
    }
    for _ in 0..3 {
        query = query.bind(cutoff);
    }
    if let Some(group) = group {
        query = query.bind(i64::from(group));
    }
    query.fetch_all(pool).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(hour: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 30)
            .and_then(|day| day.and_hms_opt(hour, 0, 0))
            .expect("valid date")
    }

    #[test]
    fn cutoff_counts_the_timeout_back_from_the_last_binaries_run() {
        assert_eq!(
            stuck_cutoff(Some(at(12)), at(20), 48),
            at(12) - TimeDelta::hours(48)
        );
    }

    #[test]
    fn cutoff_falls_back_to_now_when_no_run_is_recorded() {
        assert_eq!(stuck_cutoff(None, at(20), 2), at(18));
    }
}
