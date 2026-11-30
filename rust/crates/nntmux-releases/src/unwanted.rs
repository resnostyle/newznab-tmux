//! Stage 3, unwanted collections: delete sized collections that can never form a
//! release (par2-only, empty, under or over the size limits, too few files).
//! Mirrors `ReleaseProcessingService::deleteUnwantedCollections()`.

use nntmux_core::db::IngestionConfig;
use sqlx::MySqlPool;

use crate::collections::{BATCH_SIZE, FileCheck, delete_collections, select_ids};

/// The site-wide limits from `ingestion_configurations`. Zero means "no limit".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CollectionLimits {
    pub min_size: u64,
    pub max_size: u64,
    pub min_files: u64,
}

impl CollectionLimits {
    #[must_use]
    pub fn from_config(config: &IngestionConfig) -> Self {
        Self {
            min_size: config.min_size_to_form_release,
            max_size: config.max_size_to_form_release,
            min_files: u64::from(config.min_files_to_form_release),
        }
    }
}

/// Rows deleted per rule, for the run summary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UnwantedStats {
    pub par2_only: u64,
    pub empty: u64,
    pub min_size: u64,
    pub max_size: u64,
    pub min_files: u64,
}

/// The larger of a group's own limit and the site-wide one, as PHP's `max()` does.
#[must_use]
pub fn effective_min(group_limit: i64, site_limit: u64) -> i64 {
    i64::try_from(site_limit)
        .unwrap_or(i64::MAX)
        .max(group_limit)
}

/// Runs the filters for `group` (or all groups, with the per-group limits of each
/// active group).
pub async fn delete_unwanted(
    pool: &MySqlPool,
    group: Option<u32>,
    limits: &CollectionLimits,
    chunk: usize,
) -> Result<UnwantedStats, sqlx::Error> {
    let sized = FileCheck::Sized.value();
    let mut stats = UnwantedStats::default();

    // Only par2 files: NOT EXISTS stops at the first non-par2 binary of a collection.
    let par2_sql = format!(
        "SELECT c.id FROM collections c \
         WHERE c.filecheck = ? AND c.filesize > 0{} \
         AND EXISTS (SELECT 1 FROM binaries b WHERE b.collections_id = c.id) \
         AND NOT EXISTS (SELECT 1 FROM binaries nb \
              WHERE nb.collections_id = c.id AND nb.name NOT LIKE '%.par2%') \
         ORDER BY c.id",
        group_clause("c.groups_id", group),
    );
    let par2_ids = select_ids(pool, &par2_sql, &binds(&[sized], group)).await?;
    if !par2_ids.is_empty() {
        stats.par2_only = delete_collections(pool, &par2_ids, chunk).await?;
    }

    // Sized collections with no bytes are never released and every size filter below
    // skips them, so they would linger until part retention.
    stats.empty = delete_in_batches(
        pool,
        &format!(
            "SELECT id FROM collections WHERE filecheck = ? AND filesize = 0{}",
            group_clause("groups_id", group)
        ),
        &binds(&[sized], group),
        chunk,
    )
    .await?;

    for forming in forming_groups(pool, group).await? {
        if !has_sized_with_bytes(pool, sized, forming.id).await? {
            continue;
        }

        let min_size = effective_min(forming.min_size, limits.min_size);
        if min_size > 0 {
            stats.min_size += delete_in_batches(
                pool,
                "SELECT id FROM collections WHERE filecheck = ? AND groups_id = ? \
                 AND filesize > 0 AND filesize < ?",
                &[sized, i64::from(forming.id), min_size],
                chunk,
            )
            .await?;
        }

        if limits.max_size > 0 {
            stats.max_size += delete_in_batches(
                pool,
                "SELECT id FROM collections WHERE filecheck = ? AND groups_id = ? AND filesize > ?",
                &[sized, i64::from(forming.id), to_i64(limits.max_size)],
                chunk,
            )
            .await?;
        }

        let min_files = effective_min(forming.min_files, limits.min_files);
        if min_files > 0 {
            stats.min_files += delete_in_batches(
                pool,
                "SELECT id FROM collections WHERE filecheck = ? AND groups_id = ? \
                 AND filesize > 0 AND totalfiles < ?",
                &[sized, i64::from(forming.id), min_files],
                chunk,
            )
            .await?;
        }
    }

    Ok(stats)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FormingGroup {
    id: u32,
    min_size: i64,
    min_files: i64,
}

/// The groups whose limits apply: every active group, or the one requested. A requested
/// group without a row still gets the site-wide limits, as PHP does.
async fn forming_groups(
    pool: &MySqlPool,
    group: Option<u32>,
) -> Result<Vec<FormingGroup>, sqlx::Error> {
    const COLUMNS: &str = "SELECT id, CAST(COALESCE(minsizetoformrelease, 0) AS SIGNED), \
         CAST(COALESCE(minfilestoformrelease, 0) AS SIGNED) FROM usenet_groups";
    let rows: Vec<(u32, i64, i64)> = match group {
        None => {
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "{COLUMNS} WHERE active = 1 ORDER BY name"
            )))
            .fetch_all(pool)
            .await?
        }
        Some(id) => {
            let rows: Vec<(u32, i64, i64)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("{COLUMNS} WHERE id = ?")))
                    .bind(id)
                    .fetch_all(pool)
                    .await?;
            if rows.is_empty() {
                vec![(id, 0, 0)]
            } else {
                rows
            }
        }
    };
    Ok(rows
        .into_iter()
        .map(|(id, min_size, min_files)| FormingGroup {
            id,
            min_size,
            min_files,
        })
        .collect())
}

async fn has_sized_with_bytes(
    pool: &MySqlPool,
    sized: i64,
    group_id: u32,
) -> Result<bool, sqlx::Error> {
    let ids = select_ids(
        pool,
        "SELECT id FROM collections WHERE filecheck = ? AND groups_id = ? AND filesize > 0 LIMIT 1",
        &[sized, i64::from(group_id)],
    )
    .await?;
    Ok(!ids.is_empty())
}

/// Deletes the collections `select` returns (without ORDER BY or LIMIT), one id-ordered
/// batch at a time, until a batch deletes fewer than `BATCH_SIZE`.
async fn delete_in_batches(
    pool: &MySqlPool,
    select: &str,
    binds: &[i64],
    chunk: usize,
) -> Result<u64, sqlx::Error> {
    let batch_sql = format!("{select} ORDER BY id LIMIT {BATCH_SIZE}");
    let mut deleted = 0;
    loop {
        let ids = select_ids(pool, &batch_sql, binds).await?;
        if ids.is_empty() {
            break;
        }
        let affected = delete_collections(pool, &ids, chunk).await?;
        deleted += affected;
        if usize::try_from(affected).unwrap_or(usize::MAX) < BATCH_SIZE {
            break;
        }
    }
    Ok(deleted)
}

fn binds(values: &[i64], group: Option<u32>) -> Vec<i64> {
    let mut binds = values.to_vec();
    if let Some(group) = group {
        binds.push(i64::from(group));
    }
    binds
}

fn group_clause(column: &str, group: Option<u32>) -> String {
    match group {
        Some(_) => format!(" AND {column} = ?"),
        None => String::new(),
    }
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_larger_of_group_and_site_limit_applies() {
        assert_eq!(effective_min(0, 0), 0);
        assert_eq!(effective_min(5_000, 1_000), 5_000);
        assert_eq!(effective_min(100, 1_000), 1_000);
    }

    #[test]
    fn group_clause_only_filters_when_a_group_is_given() {
        assert_eq!(group_clause("groups_id", None), "");
        assert_eq!(group_clause("c.groups_id", Some(7)), " AND c.groups_id = ?");
    }
}
