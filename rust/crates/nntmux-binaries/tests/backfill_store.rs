//! Backfill SQL against a real MariaDB: the group pick, the first-record guard,
//! deferred part repair and the local date lookup.
//!
//! Run with the schema loaded:
//! `NNTMUX_TEST_DATABASE_URL=mysql://root:check@127.0.0.1:33118/check cargo test -p nntmux-binaries --test backfill_store -- --ignored`

use nntmux_binaries::db::{self, BackfillWindow};
use sqlx::MySqlPool;

async fn reset(pool: &MySqlPool) {
    for table in [
        "parts",
        "binaries",
        "collection_groups",
        "collections",
        "missed_parts",
        "short_groups",
        "usenet_groups",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// A backfill-enabled group whose oldest stored article was posted `days_ago` days back.
async fn insert_group(
    pool: &MySqlPool,
    name: &str,
    target: i32,
    days_ago: i64,
    first: u64,
    last: u64,
) -> u32 {
    let result = sqlx::query(
        "INSERT INTO usenet_groups \
         (name, backfill_target, first_record, first_record_postdate, last_record, active, backfill) \
         VALUES (?, ?, ?, NOW() - INTERVAL ? DAY, ?, 1, 1)",
    )
    .bind(name)
    .bind(target)
    .bind(first)
    .bind(days_ago)
    .bind(last)
    .execute(pool)
    .await
    .unwrap();
    u32::try_from(result.last_insert_id()).unwrap()
}

async fn insert_server_span(pool: &MySqlPool, name: &str, first: u64, last: u64) {
    sqlx::query("INSERT INTO short_groups (name, first_record, last_record) VALUES (?, ?, ?)")
        .bind(name)
        .bind(first)
        .bind(last)
        .execute(pool)
        .await
        .unwrap();
}

async fn first_record(pool: &MySqlPool, group_id: u32) -> u64 {
    sqlx::query_scalar("SELECT first_record FROM usenet_groups WHERE id = ?")
        .bind(group_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn missed_count(pool: &MySqlPool, group_id: u32) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM missed_parts WHERE groups_id = ?")
        .bind(group_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One collection, binary and part for `article` in `group_id`, with `date` as given.
async fn insert_part(pool: &MySqlPool, group_id: u32, article: u64, date: Option<&str>) {
    let collection = sqlx::query(
        "INSERT INTO collections (subject, groups_id, collectionhash, date) VALUES (?, ?, ?, ?)",
    )
    .bind(format!("subject {article}"))
    .bind(group_id)
    .bind(vec![article as u8; 20])
    .bind(date)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_id();
    let binary =
        sqlx::query("INSERT INTO binaries (binaryhash, name, collections_id) VALUES (?, ?, ?)")
            .bind(vec![article as u8; 16])
            .bind(format!("binary {article}"))
            .bind(collection)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_id();
    sqlx::query(
        "INSERT INTO parts (binaries_id, messageid, number, partnumber, size) VALUES (?, '<p@x>', ?, 1, 10)",
    )
    .bind(binary)
    .bind(article)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "needs NNTMUX_TEST_DATABASE_URL pointing at MariaDB with the schema loaded"]
async fn backfill_sql_round_trips_against_mariadb() {
    let url = std::env::var("NNTMUX_TEST_DATABASE_URL").expect("NNTMUX_TEST_DATABASE_URL");
    let pool = MySqlPool::connect(&url).await.expect("connect");

    // Group pick, per-group target: the group's own `backfill_target` is the lookback.
    reset(&pool).await;
    let target_group = insert_group(&pool, "alt.binaries.target", 5, 1, 500, 1000).await;
    insert_server_span(&pool, "alt.binaries.target", 100, 1000).await;
    let picked = db::backfill_candidate(&pool, 0, BackfillWindow::PerGroupTarget)
        .await
        .unwrap()
        .expect("a group inside its 5-day target");
    assert_eq!(picked.id, target_group);
    assert_eq!((picked.our_first, picked.their_first), (500, 100));
    // A fixed window of 0 days selects nothing, as PHP's `INTERVAL 0 DAY` does.
    assert!(
        db::backfill_candidate(&pool, 0, BackfillWindow::Days(0))
            .await
            .unwrap()
            .is_none()
    );

    // Group pick, safe date: a group whose oldest article is 3 days old is inside a
    // 5-day window but not a 2-day one.
    reset(&pool).await;
    insert_group(&pool, "alt.binaries.safe", 1, 3, 500, 1000).await;
    insert_server_span(&pool, "alt.binaries.safe", 100, 1000).await;
    assert!(
        db::backfill_candidate(&pool, 0, BackfillWindow::Days(5))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        db::backfill_candidate(&pool, 0, BackfillWindow::Days(2))
            .await
            .unwrap()
            .is_none()
    );

    // The first-record cursor only moves back, and only for an older article.
    reset(&pool).await;
    let cursor_group = insert_group(&pool, "alt.binaries.cursor", 1, 3, 500, 1000).await;
    db::advance_first_record(&pool, cursor_group, 300, 1_600_000_000)
        .await
        .unwrap();
    assert_eq!(first_record(&pool, cursor_group).await, 300);
    db::advance_first_record(&pool, cursor_group, 400, 1_650_000_000)
        .await
        .unwrap();
    assert_eq!(first_record(&pool, cursor_group).await, 300);

    // Deferred ranges queue once each, with zero attempts, and cross the 500-row chunk.
    reset(&pool).await;
    let defer_group = insert_group(&pool, "alt.binaries.defer", 1, 3, 500, 1000).await;
    db::defer_range(&pool, defer_group, 1, 1200).await.unwrap();
    assert_eq!(missed_count(&pool, defer_group).await, 1200);
    db::defer_range(&pool, defer_group, 1, 1200).await.unwrap();
    assert_eq!(missed_count(&pool, defer_group).await, 1200);
    let attempts: i64 = sqlx::query_scalar(
        "SELECT CAST(MAX(attempts) AS SIGNED) FROM missed_parts WHERE groups_id = ?",
    )
    .bind(defer_group)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, 0);

    // Local date lookup: a stored part gives its collection's date, a collection with no
    // date gives `Some(None)`, an unknown number gives `None`, and another group never matches.
    reset(&pool).await;
    let local_group = insert_group(&pool, "alt.binaries.local", 1, 3, 500, 1000).await;
    let other_group = insert_group(&pool, "alt.binaries.other", 1, 3, 500, 1000).await;
    insert_part(&pool, local_group, 77, Some("2014-06-26 13:08:22")).await;
    insert_part(&pool, local_group, 78, None).await;
    assert_eq!(
        db::local_article_date(&pool, local_group, 77)
            .await
            .unwrap(),
        Some(Some(1_403_788_102))
    );
    assert_eq!(
        db::local_article_date(&pool, local_group, 78)
            .await
            .unwrap(),
        Some(None)
    );
    assert_eq!(
        db::local_article_date(&pool, local_group, 79)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        db::local_article_date(&pool, other_group, 77)
            .await
            .unwrap(),
        None
    );
}
