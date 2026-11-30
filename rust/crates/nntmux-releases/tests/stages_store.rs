//! Release stages 1-3 against a real MariaDB: stuck-collection cleanup, sized
//! promotion and unwanted-collection deletes.
//!
//! Run with the schema loaded:
//! `NNTMUX_TEST_DATABASE_URL=mysql://root:check@127.0.0.1:33118/check cargo test -p nntmux-releases --test stages_store -- --ignored`

use chrono::Utc;
use nntmux_releases::cleanup::{delete_stuck_collections, stuck_cutoff};
use nntmux_releases::collections::groups_with_collections;
use nntmux_releases::reconcile::{ReconcileSettings, count_complete, reconcile_incomplete};
use nntmux_releases::sizing::promote_sized;
use nntmux_releases::stages::{CollectionStageConfig, GroupReport, process_group_collections};
use nntmux_releases::unwanted::{CollectionLimits, UnwantedStats, delete_unwanted};
use sqlx::MySqlPool;

async fn reset(pool: &MySqlPool) {
    for table in [
        "parts",
        "binaries",
        "collection_groups",
        "collections",
        "usenet_groups",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn group(pool: &MySqlPool, name: &str, min_size: i64, min_files: i32) -> u32 {
    let result = sqlx::query(
        "INSERT INTO usenet_groups (name, active, backfill, minsizetoformrelease, minfilestoformrelease) \
         VALUES (?, 1, 1, ?, ?)",
    )
    .bind(name)
    .bind(min_size)
    .bind(min_files)
    .execute(pool)
    .await
    .unwrap();
    u32::try_from(result.last_insert_id()).unwrap()
}

/// A collection with a unique hash from `tag`. `last_seen_at` and `dateadded` start NULL.
async fn collection(
    pool: &MySqlPool,
    group_id: u32,
    filecheck: i64,
    filesize: u64,
    totalfiles: u32,
    tag: u8,
) -> u32 {
    let result = sqlx::query(
        "INSERT INTO collections (subject, groups_id, collectionhash, filecheck, filesize, totalfiles) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(format!("subject {tag}"))
    .bind(group_id)
    .bind(vec![tag; 20])
    .bind(filecheck)
    .bind(filesize)
    .bind(totalfiles)
    .execute(pool)
    .await
    .unwrap();
    u32::try_from(result.last_insert_id()).unwrap()
}

async fn set_last_seen_days_ago(pool: &MySqlPool, collection_id: u32, days: i64) {
    sqlx::query("UPDATE collections SET last_seen_at = NOW() - INTERVAL ? DAY WHERE id = ?")
        .bind(days)
        .bind(collection_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_dateadded_days_ago(pool: &MySqlPool, collection_id: u32, days: i64) {
    sqlx::query("UPDATE collections SET dateadded = NOW() - INTERVAL ? DAY WHERE id = ?")
        .bind(days)
        .bind(collection_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_dateadded_hours_ago(pool: &MySqlPool, collection_id: u32, hours: i64) {
    sqlx::query("UPDATE collections SET dateadded = NOW() - INTERVAL ? HOUR WHERE id = ?")
        .bind(hours)
        .bind(collection_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn binary(pool: &MySqlPool, collection_id: u32, name: &str, tag: u8) -> u64 {
    sqlx::query("INSERT INTO binaries (binaryhash, name, collections_id) VALUES (?, ?, ?)")
        .bind(vec![tag; 16])
        .bind(name)
        .bind(collection_id)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_id()
}

async fn part(pool: &MySqlPool, binary_id: u64, number: u32) {
    sqlx::query(
        "INSERT INTO parts (binaries_id, messageid, number, partnumber, size) VALUES (?, '<p@x>', ?, 1, 10)",
    )
    .bind(binary_id)
    .bind(number)
    .execute(pool)
    .await
    .unwrap();
}

/// A binary that expects `total_parts` parts.
async fn binary_expecting(
    pool: &MySqlPool,
    collection_id: u32,
    name: &str,
    tag: u8,
    total_parts: u32,
) -> u64 {
    let id = binary(pool, collection_id, name, tag).await;
    sqlx::query("UPDATE binaries SET totalparts = ? WHERE id = ?")
        .bind(total_parts)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// A part with its own part number and size (the `part` helper is always part 1, size 10).
async fn numbered_part(pool: &MySqlPool, binary_id: u64, number: u32, part_number: u32, size: u32) {
    sqlx::query(
        "INSERT INTO parts (binaries_id, messageid, number, partnumber, size) VALUES (?, '<p@x>', ?, ?, ?)",
    )
    .bind(binary_id)
    .bind(number)
    .bind(part_number)
    .bind(size)
    .execute(pool)
    .await
    .unwrap();
}

/// A binary with `parts` stored parts of 10 bytes each, out of `total_parts` expected.
async fn stored_binary(
    pool: &MySqlPool,
    collection_id: u32,
    tag: u8,
    total_parts: u32,
    parts: u32,
) {
    let id = binary_expecting(
        pool,
        collection_id,
        &format!("file{tag}.rar"),
        tag,
        total_parts,
    )
    .await;
    for part_number in 1..=parts {
        numbered_part(
            pool,
            id,
            u32::from(tag) * 100 + part_number,
            part_number,
            10,
        )
        .await;
    }
}

async fn set_subject(pool: &MySqlPool, collection_id: u32, subject: &str) {
    sqlx::query("UPDATE collections SET subject = ? WHERE id = ?")
        .bind(subject)
        .bind(collection_id)
        .execute(pool)
        .await
        .unwrap();
}

/// `(filecheck, filesize, totalfiles)`.
async fn state(pool: &MySqlPool, collection_id: u32) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT CAST(filecheck AS SIGNED), CAST(filesize AS SIGNED), CAST(totalfiles AS SIGNED) \
         FROM collections WHERE id = ?",
    )
    .bind(collection_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn remaining_ids(pool: &MySqlPool) -> Vec<u32> {
    sqlx::query_scalar("SELECT id FROM collections ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn count(pool: &MySqlPool, sql: &'static str, id: u64) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn filecheck(pool: &MySqlPool, collection_id: u32) -> i64 {
    sqlx::query_scalar("SELECT filecheck FROM collections WHERE id = ?")
        .bind(collection_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs NNTMUX_TEST_DATABASE_URL pointing at MariaDB with the schema loaded"]
async fn release_stages_round_trip_against_mariadb() {
    let url = std::env::var("NNTMUX_TEST_DATABASE_URL").expect("NNTMUX_TEST_DATABASE_URL");
    let pool = MySqlPool::connect(&url).await.expect("connect");

    stuck_collections_are_deleted_with_their_parts(&pool).await;
    incomplete_collections_are_reconciled(&pool).await;
    sized_promotion_follows_the_group_filter(&pool).await;
    unwanted_collections_are_deleted_by_rule(&pool).await;
    unwanted_collections_use_the_group_limit(&pool).await;
    a_group_pass_runs_the_stages_in_order(&pool).await;
}

async fn stuck_collections_are_deleted_with_their_parts(pool: &MySqlPool) {
    reset(pool).await;
    let g = group(pool, "alt.binaries.stuck", 0, 0).await;

    // Stale and in a stuck status: deleted, with its binary and parts.
    let stale = collection(pool, g, 0, 0, 1, 1).await;
    set_last_seen_days_ago(pool, stale, 10).await;
    let stale_binary = binary(pool, stale, "stale.rar", 1).await;
    part(pool, stale_binary, 1).await;

    // ObfuscatedHold is in the stuck-cleanup set too.
    let held = collection(pool, g, 17, 0, 1, 2).await;
    set_last_seen_days_ago(pool, held, 10).await;

    // No last_seen_at: falls back to dateadded, which is old.
    let never_seen = collection(pool, g, 0, 0, 1, 3).await;
    set_dateadded_days_ago(pool, never_seen, 10).await;

    // Recent, so not stuck.
    let recent = collection(pool, g, 0, 0, 1, 4).await;
    set_last_seen_days_ago(pool, recent, 1).await;

    // Old, but its status is not a stuck-cleanup one.
    let complete = collection(pool, g, 2, 0, 1, 5).await;
    set_last_seen_days_ago(pool, complete, 10).await;

    // No timestamps at all: added defaults to now, so not stuck.
    let fresh = collection(pool, g, 0, 0, 1, 6).await;

    let cutoff = stuck_cutoff(None, Utc::now().naive_utc(), 48);
    let deleted = delete_stuck_collections(pool, Some(g), cutoff, 500)
        .await
        .unwrap();
    assert_eq!(deleted, 3);
    assert_eq!(remaining_ids(pool).await, vec![recent, complete, fresh]);
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM binaries WHERE collections_id = ?",
            u64::from(stale)
        )
        .await,
        0
    );
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM parts WHERE binaries_id = ?",
            stale_binary
        )
        .await,
        0
    );
}

async fn incomplete_collections_are_reconciled(pool: &MySqlPool) {
    reset(pool).await;
    let g = group(pool, "alt.binaries.reconcile", 0, 0).await;
    let other = group(pool, "alt.binaries.reconcile2", 0, 0).await;
    // A batch of 2 makes the keyset walk several pages.
    let mut settings = ReconcileSettings {
        delay_hours: 2,
        batch: 2,
        hold_nzbsplit: true,
    };

    // Already CompleteParts with a stale size: the parts are the authority, so the size is
    // recounted and the status stays.
    let ready = collection(pool, g, 2, 0, 2, 40).await;
    stored_binary(pool, ready, 40, 2, 2).await;
    stored_binary(pool, ready, 41, 1, 1).await;

    // Young and not yet CompleteParts: reconcile does not visit it. The binaries job promotes
    // young collections as parts arrive.
    let young_incomplete = collection(pool, g, 0, 0, 2, 42).await;
    stored_binary(pool, young_incomplete, 42, 1, 1).await;
    stored_binary(pool, young_incomplete, 43, 2, 1).await;

    // Old and incomplete: the file count drops to the files seen and it is promoted.
    let stale = collection(pool, g, 0, 0, 3, 44).await;
    set_dateadded_days_ago(pool, stale, 10).await;
    stored_binary(pool, stale, 44, 1, 1).await;

    // Old NZBSPLIT set: held while the hold is on.
    let nzbsplit = collection(pool, g, 0, 0, 3, 45).await;
    set_subject(pool, nzbsplit, "x__NZBSPLIT__x [1/3]").await;
    set_dateadded_days_ago(pool, nzbsplit, 10).await;
    stored_binary(pool, nzbsplit, 45, 1, 1).await;

    // Sized collections are outside the reconcile statuses and stay as they are.
    let sized = collection(pool, g, 3, 777, 1, 46).await;

    // Another group's complete collection, for the group filter.
    let elsewhere = collection(pool, other, 2, 0, 1, 47).await;
    stored_binary(pool, elsewhere, 47, 1, 1).await;

    reconcile_incomplete(pool, Some(g), &settings)
        .await
        .unwrap();
    assert_eq!(state(pool, ready).await, (2, 30, 2));
    assert_eq!(state(pool, young_incomplete).await, (0, 0, 2));
    assert_eq!(state(pool, stale).await, (2, 10, 1));
    assert_eq!(state(pool, nzbsplit).await, (0, 10, 3));
    assert_eq!(state(pool, sized).await, (3, 777, 1));
    assert_eq!(state(pool, elsewhere).await, (2, 0, 1));
    assert_eq!(count_complete(pool, Some(g)).await.unwrap(), 2);

    // Without the hold the NZBSPLIT set takes the stale path, and all groups are covered.
    settings.hold_nzbsplit = false;
    reconcile_incomplete(pool, None, &settings).await.unwrap();
    assert_eq!(state(pool, nzbsplit).await, (2, 10, 1));
    assert_eq!(state(pool, elsewhere).await, (2, 10, 1));
    assert_eq!(state(pool, young_incomplete).await, (0, 0, 2));
    assert_eq!(count_complete(pool, None).await.unwrap(), 4);

    // Binary aggregates are rewritten from the stored parts.
    let (current, size, check): (i64, i64, i64) = sqlx::query_as(
        "SELECT CAST(currentparts AS SIGNED), CAST(partsize AS SIGNED), CAST(partcheck AS SIGNED) \
         FROM binaries WHERE collections_id = ? AND totalparts = 2",
    )
    .bind(ready)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((current, size, check), (2, 20, 1));
}

async fn sized_promotion_follows_the_group_filter(pool: &MySqlPool) {
    reset(pool).await;
    let g = group(pool, "alt.binaries.sized", 0, 0).await;
    let other = group(pool, "alt.binaries.other", 0, 0).await;

    let complete = collection(pool, g, 2, 500, 1, 10).await;
    let incomplete = collection(pool, g, 1, 500, 1, 11).await;
    let other_complete = collection(pool, other, 2, 500, 1, 12).await;

    let promoted = promote_sized(pool, Some(g), 500).await.unwrap();
    assert_eq!(promoted, 1);
    assert_eq!(filecheck(pool, complete).await, 3);
    assert_eq!(filecheck(pool, incomplete).await, 1);
    assert_eq!(filecheck(pool, other_complete).await, 2);

    // A batch size of one walks the keyset and still finds the other group's row.
    let promoted_all = promote_sized(pool, None, 1).await.unwrap();
    assert_eq!(promoted_all, 1);
    assert_eq!(filecheck(pool, other_complete).await, 3);
}

async fn unwanted_collections_are_deleted_by_rule(pool: &MySqlPool) {
    reset(pool).await;
    let g = group(pool, "alt.binaries.unwanted", 0, 0).await;
    let limits = CollectionLimits {
        min_size: 1_000,
        max_size: 10_000_000,
        min_files: 3,
    };

    let par2_only = collection(pool, g, 3, 5_000, 5, 20).await;
    let par2_binary = binary(pool, par2_only, "x.vol01+02.par2", 20).await;
    part(pool, par2_binary, 1).await;

    // A non-par2 binary keeps a collection out of the par2-only rule.
    let mixed = collection(pool, g, 3, 5_000, 5, 21).await;
    binary(pool, mixed, "a.rar", 21).await;
    binary(pool, mixed, "b.vol01+02.par2", 22).await;

    let empty = collection(pool, g, 3, 0, 5, 23).await;
    let too_small = collection(pool, g, 3, 500, 5, 24).await;
    let too_big = collection(pool, g, 3, 20_000_000, 5, 25).await;
    let too_few_files = collection(pool, g, 3, 5_000, 2, 26).await;

    let stats = delete_unwanted(pool, Some(g), &limits, 500).await.unwrap();
    assert_eq!(
        stats,
        UnwantedStats {
            par2_only: 1,
            empty: 1,
            min_size: 1,
            max_size: 1,
            min_files: 1,
        }
    );
    assert_eq!(remaining_ids(pool).await, vec![mixed]);
    for gone in [par2_only, empty, too_small, too_big, too_few_files] {
        assert_eq!(
            count(
                pool,
                "SELECT COUNT(*) FROM collections WHERE id = ?",
                u64::from(gone)
            )
            .await,
            0
        );
    }
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM parts WHERE binaries_id = ?",
            par2_binary
        )
        .await,
        0
    );
}

async fn unwanted_collections_use_the_group_limit(pool: &MySqlPool) {
    reset(pool).await;
    // The group's own minimum (6000) beats the site-wide one (1000).
    let g = group(pool, "alt.binaries.grouplimit", 6_000, 0).await;
    let limits = CollectionLimits {
        min_size: 1_000,
        max_size: 0,
        min_files: 0,
    };

    collection(pool, g, 3, 5_000, 5, 30).await;
    let over_group_limit = collection(pool, g, 3, 7_000, 5, 31).await;

    let stats = delete_unwanted(pool, Some(g), &limits, 500).await.unwrap();
    assert_eq!(
        stats,
        UnwantedStats {
            min_size: 1,
            ..UnwantedStats::default()
        }
    );
    assert_eq!(remaining_ids(pool).await, vec![over_group_limit]);
}

async fn a_group_pass_runs_the_stages_in_order(pool: &MySqlPool) {
    reset(pool).await;
    let g = group(pool, "alt.binaries.pass", 0, 0).await;
    let inactive = group(pool, "alt.binaries.inactive", 0, 0).await;
    sqlx::query("UPDATE usenet_groups SET active = 0, backfill = 0 WHERE id = ?")
        .bind(inactive)
        .execute(pool)
        .await
        .unwrap();
    group(pool, "alt.binaries.empty", 0, 0).await;
    collection(pool, inactive, 0, 0, 1, 50).await;

    // Stage 1: stuck for days, deleted before it can be reconciled.
    let stuck = collection(pool, g, 0, 0, 1, 51).await;
    set_last_seen_days_ago(pool, stuck, 10).await;

    // Stale but not stuck, complete, and tiny: reconciled, sized, then dropped as too small.
    let tiny = collection(pool, g, 0, 0, 1, 52).await;
    set_dateadded_hours_ago(pool, tiny, 5).await;
    stored_binary(pool, tiny, 52, 1, 1).await;

    // Stale, complete and big enough: ends up sized.
    let keeper = collection(pool, g, 0, 0, 1, 53).await;
    set_dateadded_hours_ago(pool, keeper, 5).await;
    let keeper_binary = binary_expecting(pool, keeper, "keeper.rar", 53, 2).await;
    numbered_part(pool, keeper_binary, 5301, 1, 600).await;
    numbered_part(pool, keeper_binary, 5302, 2, 600).await;

    // Only active or backfill groups that hold collections are worked.
    assert_eq!(
        groups_with_collections(pool).await.unwrap(),
        vec![(g, "alt.binaries.pass".to_owned())]
    );

    let config = CollectionStageConfig {
        reconcile: ReconcileSettings {
            delay_hours: 2,
            batch: 500,
            hold_nzbsplit: true,
        },
        limits: CollectionLimits {
            min_size: 1_000,
            max_size: 0,
            min_files: 0,
        },
        stuck_cutoff: stuck_cutoff(None, Utc::now().naive_utc(), 48),
        sql_chunk: 500,
    };
    let report = process_group_collections(pool, g, &config).await.unwrap();
    assert_eq!(
        report,
        GroupReport {
            stuck_deleted: 1,
            reconciled: 2,
            promoted: 2,
            unwanted: UnwantedStats {
                min_size: 1,
                ..UnwantedStats::default()
            },
        }
    );
    assert_eq!(state(pool, keeper).await, (3, 1_200, 1));
    assert!(!remaining_ids(pool).await.contains(&stuck));
    assert!(!remaining_ids(pool).await.contains(&tiny));
}
