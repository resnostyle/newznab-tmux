//! Stage 2, sized promotion: collections whose parts are complete move from
//! `CompleteParts` to `Sized`. Mirrors `ReleaseProcessingService::processCollectionSizes()`.

use sqlx::{AssertSqlSafe, MySqlPool};

use crate::collections::{FileCheck, placeholders, select_ids};

/// Promotes every complete-parts collection for `group` (or all groups), `batch` ids at a
/// time. Returns the number promoted.
pub async fn promote_sized(
    pool: &MySqlPool,
    group: Option<u32>,
    batch: usize,
) -> Result<u64, sqlx::Error> {
    let complete = FileCheck::CompleteParts.value();
    let sized = FileCheck::Sized.value();
    let group_sql = if group.is_some() {
        " AND groups_id = ?"
    } else {
        ""
    };
    let select = format!(
        "SELECT id FROM collections WHERE id > ? AND filecheck = ?{group_sql} ORDER BY id LIMIT {batch}"
    );

    let mut promoted = 0;
    let mut last_id = 0i64;
    loop {
        let mut binds = vec![last_id, complete];
        if let Some(group) = group {
            binds.push(i64::from(group));
        }
        let ids = select_ids(pool, &select, &binds).await?;
        let Some(&last) = ids.last() else {
            break;
        };
        last_id = i64::from(last);

        // Re-checks the status: a collection another worker moved on from between the
        // SELECT and this UPDATE must not be pulled back to Sized.
        let update = format!(
            "UPDATE collections SET filecheck = ? WHERE id IN ({}) AND filecheck = ?",
            placeholders(ids.len())
        );
        let mut query = sqlx::query(AssertSqlSafe(update)).bind(sized);
        for id in &ids {
            query = query.bind(*id);
        }
        promoted += query.bind(complete).execute(pool).await?.rows_affected();

        if ids.len() < batch {
            break;
        }
    }
    Ok(promoted)
}
